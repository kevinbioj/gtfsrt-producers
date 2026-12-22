//! Les infos trafic, relevées puis analysées.
//!
//! Ce module ne fait que lire et analyser : ce qu'on en tire — les modifications qui valent, les arrêts
//! à sauter — se rebâtit ailleurs, à chaque analyse (cf. `ModificationIndex`).
//!
//! Les infos trafic republiées sont toujours celles du dernier relevé réussi : elles sont publiées dès
//! le relevé (cf. [`ServiceAlerts::receive`]), sans attendre l'IA. L'analyse suit, en arrière-plan ; elle
//! ajoute leur période d'impact à celles que le cache ne connaissait pas encore.

use std::sync::Arc;
use std::time::Duration;

use base64::Engine;
use base64::engine::general_purpose::STANDARD as BASE64;
use gtfsrt_common::gtfs_rt::{Alert, Effect, EntitySelector};
use rustc_hash::{FxHashMap, FxHashSet};
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};
use sha1::{Digest, Sha1};

use super::alert_text::{join_translations, plain_alert, translations};
use super::removed_stops::{resolve_removed_stop, resolve_served_stops};
use super::static_gtfs::{StaticGtfs, canonical_stop_ids};
use super::stop_names::stop_name_position;
use crate::ai::analyze_alert::{AlertAnalysis, AlertInput, AlertPeriod, AlertRouteContext, AnalysisCache};
use crate::config::ServedStop;
use crate::network::local_id;
use crate::utils::collections::{Id, Map, Set};
use crate::utils::time::today;

/// Une info trafic analysée, réduite à ce qui sert à bâtir les index.
///
/// Elle est retenue telle quelle d'un relevé à l'autre, et c'est ce qui permet de rebâtir l'index des
/// modifications à tout moment — quand les périodes basculent, ou quand une saisie change — sans
/// refaire tourner l'IA ni attendre le relevé suivant (cf. `ModificationIndex`).
#[derive(Clone, Debug, Default, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase", default)]
pub struct AnalyzedAlert {
    /// L'identifiant d'entité du flux amont : c'est lui que porte `service_alert_id`.
    pub alert_id: Option<String>,
    pub alert_number: String,
    pub header_text: String,
    pub description_text: String,
    pub periods: Vec<AlertPeriod>,
    /// Les lignes du réseau que l'info trafic cite, dans l'ordre où elle les cite.
    pub route_ids: Vec<Id>,
    /// Les quais supprimés que l'analyse donne, par ligne et par sens — `None` pour les deux sens.
    pub contributions: Vec<AlertContribution>,
}

/// Des quais supprimés sur une ligne, dans un sens ou dans les deux.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct AlertContribution {
    pub route_id: Id,
    pub direction_id: Option<i64>,
    pub stop_ids: Set<Id>,
}

/// Une info trafic prête à être republiée, son numéro — ce qui s'en règle s'y rattache (cf.
/// `AlertSettings`) —, et les réseaux dont elle cite des lignes. Son alerte garde la période de
/// communication du flux amont ; celle qui se republie, et la période d'impact, se déduisent des
/// périodes que l'analyse a lues (cf. `published_periods`) — `None` tant qu'elle n'est pas analysée.
#[derive(Clone, Debug)]
pub struct AlertEntity {
    pub alert_number: String,
    pub networks: FxHashSet<String>,
    /// L'identifiant sous lequel elle est republiée (cf. [`republished_alert_id`]).
    pub id: String,
    pub alert: Alert,
    /// L'empreinte de l'alerte telle que le flux la donne (cf. [`source_key`]).
    pub source_key: String,
    pub periods: Option<Vec<AlertPeriod>>,
    /// Celles que donne la source (cf. [`SourceAlert`]).
    source_periods: Vec<AlertPeriod>,
}

impl AlertEntity {
    /// Les périodes de la perturbation : celles que lit l'analyse, à défaut celles de la source.
    fn periods_of(&self, analysis: &AlertAnalysis) -> Vec<AlertPeriod> {
        if analysis.periods.is_empty() { self.source_periods.clone() } else { analysis.periods.clone() }
    }
}

/// Un relevé du flux amont : les infos trafic à republier, et de quoi les analyser — dans le même ordre.
#[derive(Debug, Default)]
pub struct AlertsSnapshot {
    entities: Vec<AlertEntity>,
    inputs: Arc<Vec<AlertInput>>,
    feed_alert_ids: FxHashSet<String>,
    header_timestamp: Option<i64>,
}

/// L'identifiant sous lequel une info trafic est republiée dans nos trip updates, et que citent donc
/// nos `service_alert_id` : celui du flux amont, préfixé pour ne jamais rencontrer ceux de nos entités.
pub fn republished_alert_id(alert_id: &str) -> String {
    format!("SA:{alert_id}")
}

pub struct ServiceAlerts {
    /// Quais desservis malgré l'info trafic qui les annonce supprimés.
    served_stops: &'static [ServedStop],
    /// Les infos trafic analysées (cf. [`AnalyzedAlert`]).
    pub alerts: Vec<AnalyzedAlert>,
    snapshot: AlertsSnapshot,
    /// Le rang du dernier relevé publié : c'est lui qu'une analyse doit trouver en finissant.
    revision: u64,
}

impl ServiceAlerts {
    pub fn new(served_stops: &'static [ServedStop]) -> Self {
        Self { served_stops, alerts: Vec::new(), snapshot: AlertsSnapshot::default(), revision: 0 }
    }

    /// Les infos trafic du réseau telles que le flux amont les publie, prêtes à être republiées (cf.
    /// [`republished_alert_id`]). L'analyse n'y est pour rien : une alerte que l'IA n'a pas su lire
    /// reste une info trafic du réseau.
    pub fn entities(&self) -> &[AlertEntity] {
        &self.snapshot.entities
    }

    pub fn header_timestamp(&self) -> Option<i64> {
        self.snapshot.header_timestamp
    }

    /// Prend un relevé pour relevé courant.
    pub fn receive(&mut self, mut snapshot: AlertsSnapshot, cache: &AnalysisCache) {
        // Les périodes que le cache connaît sont posées avant publication : une alerte déjà analysée
        // ne perd pas les siennes le temps que l'analyse repasse.
        let analyses = cache.analyses(&snapshot.inputs);
        apply_analyzed_periods(&mut snapshot, &analyses);
        self.snapshot = snapshot;
        self.revision += 1;
    }

    /// Ce qu'il y a à analyser du relevé courant, et le rang de ce relevé.
    pub fn inputs(&self) -> (u64, Arc<Vec<AlertInput>>) {
        (self.revision, self.snapshot.inputs.clone())
    }

    /// Retient l'analyse d'un relevé. Faux si un plus récent a été publié entre-temps : c'est lui qu'il
    /// reste à analyser.
    ///
    /// L'analyse rejoue TOUJOURS, même à flux inchangé : les périodes qu'elle porte ont des heures
    /// (travaux de nuit), et l'indexation qui suit doit les re-jauger. Aucun réappel IA n'en découle :
    /// à texte inchangé, le cache la sert entièrement.
    pub fn analyzed(&mut self, revision: u64, cache: &mut AnalysisCache, gtfs: &StaticGtfs) -> bool {
        if revision != self.revision {
            return false;
        }
        let mut analyses = cache.analyses(&self.snapshot.inputs);
        // Celles que l'IA n'a pas su lire restent des infos trafic du réseau, sans arrêt supprimé ni période.
        for input in self.snapshot.inputs.iter() {
            analyses.entry(input.id.clone()).or_default();
        }
        apply_analyzed_periods(&mut self.snapshot, &analyses);
        self.alerts = analyzed_alerts(self.served_stops, &self.snapshot, &analyses, gtfs);
        // Persiste le cache IA (alertes disparues purgées) pour éviter tout réappel au redémarrage.
        cache.prune(&self.snapshot.feed_alert_ids);
        cache.flush();
        true
    }
}

// ---

/// Délai au-delà duquel un relevé du flux amont est abandonné : le suivant le remplacera.
pub const FETCH_TIMEOUT: Duration = Duration::from_secs(30);

/// Une info trafic telle que sa source la donne.
#[derive(Debug, Default)]
pub struct SourceAlert {
    pub id: String,
    /// Ses textes peuvent être en HTML. Sa période de communication est la fenêtre où elle s'affiche ; ses autres
    /// périodes ne sont pas lues.
    pub alert: Alert,
    /// Quand la perturbation a cours, si la source le dit : cela vaut tant que l'analyse du texte n'en dit rien.
    pub periods: Vec<AlertPeriod>,
}

/// Tire d'un relevé les infos trafic à republier, sans rien analyser : celles qui citent une ligne connue, ou toutes si
/// le GTFS ne décrit qu'un réseau — celles qui ne visent que des arrêts, ou le réseau entier, sont alors les siennes.
pub fn read_alerts(
    alerts: impl IntoIterator<Item = SourceAlert>,
    gtfs: &StaticGtfs,
    header_timestamp: Option<i64>,
) -> AlertsSnapshot {
    let today = today().to_string();
    let mut entities = Vec::new();
    let mut inputs = Vec::new();
    let mut feed_alert_ids = FxHashSet::default();
    for SourceAlert { id: alert_id, mut alert, periods } in alerts {
        feed_alert_ids.insert(alert_id.clone());

        let mut informed: Vec<Informed> =
            std::mem::take(&mut alert.informed_entity).into_iter().map(Informed::from).collect();
        name_known_routes(&mut informed, gtfs);
        let route_ids = network_routes(&informed, gtfs);
        let networks: FxHashSet<String> = match gtfs.networks.single() {
            Some(network) => FxHashSet::from_iter([network.to_owned()]),
            None => route_ids.iter().map(|route_id| gtfs.networks.of(route_id).to_owned()).collect(),
        };
        if networks.is_empty() {
            continue;
        }

        let header_text = join_translations(&alert.header_text);
        let description_text = join_translations(&alert.description_text);
        let mut alert = plain_alert(alert);
        let mut informed = with_canonical_stops(informed, gtfs);
        if alert.effect == Some(Effect::AccessibilityIssue as i32) {
            let text =
                format!("{} {}", join_translations(&alert.header_text), join_translations(&alert.description_text));
            add_accessibility_stops(&mut informed, &route_ids, &text, gtfs);
        }
        let source_key = source_key(&alert, &informed);
        alert.informed_entity = informed.into_iter().map(|informed| informed.entity).collect();

        entities.push(AlertEntity {
            alert_number: alert_number(&alert_id).to_owned(),
            networks,
            id: republished_alert_id(&alert_id),
            alert,
            source_key,
            periods: Some(periods.clone()).filter(|periods| !periods.is_empty()),
            source_periods: periods,
        });
        inputs.push(AlertInput {
            id: alert_id,
            header_text,
            description_text,
            routes: route_ids.iter().map(|route_id| route_context(route_id, gtfs)).collect(),
            today: today.clone(),
        });
    }

    AlertsSnapshot { entities, inputs: Arc::new(inputs), feed_alert_ids, header_timestamp }
}

/// Pose sur les infos trafic à republier les périodes que lit leur analyse, quand elle est connue.
fn apply_analyzed_periods(snapshot: &mut AlertsSnapshot, analyses: &FxHashMap<String, AlertAnalysis>) {
    for (entity, input) in snapshot.entities.iter_mut().zip(snapshot.inputs.iter()) {
        if let Some(analysis) = analyses.get(&input.id) {
            entity.periods = Some(entity.periods_of(analysis));
        }
    }
}

/// Les alertes analysées, leurs noms d'arrêt résolus en quais, ligne par ligne et sens par sens.
///
/// La résolution tourne pour TOUTES les alertes, en vigueur ou non : c'est l'indexation qui départage —
/// le feed ne doit annoncer que ce qui est en vigueur, quand l'interface doit aussi montrer ce qui
/// vient, un tracé de déviation se préparant à l'avance.
fn analyzed_alerts(
    served_stops: &[ServedStop],
    snapshot: &AlertsSnapshot,
    analyses: &FxHashMap<String, AlertAnalysis>,
    gtfs: &StaticGtfs,
) -> Vec<AnalyzedAlert> {
    // Résolu à chaque analyse : le GTFS statique se recharge sous nos pieds, et avec lui les quais.
    let served_stops = resolve_served_stops(served_stops, gtfs);

    let analyzed = snapshot.entities.iter().zip(snapshot.inputs.iter()).filter_map(|(entity, input)| {
        let analysis = analyses.get(&input.id)?;
        let alert_number = alert_number(&input.id);
        let served = served_stops.get(alert_number);
        let mut contributions = Vec::new();

        for removed_stop in &analysis.removed_stops {
            for route in &removed_stop.routes {
                if !input.routes.iter().any(|known| *known.route_id == *route.route_id) {
                    continue;
                }
                let served = served.and_then(|routes| routes.get(route.route_id.as_str()));
                contributions.extend(resolve_removed_stop(
                    gtfs,
                    removed_stop,
                    &route.route_id,
                    route.direction_id,
                    served,
                ));
            }
        }

        Some(AnalyzedAlert {
            alert_id: Some(input.id.clone()),
            alert_number: alert_number.to_owned(),
            header_text: input.header_text.clone(),
            description_text: input.description_text.clone(),
            periods: entity.periods_of(analysis),
            route_ids: input.routes.iter().map(|route| route.route_id.clone()).collect(),
            contributions,
        })
    });
    analyzed.collect()
}

/// Une entité touchée, et si nous l'avons réécrite : l'empreinte de l'alerte en dépend (cf. [`source_key`]).
#[derive(Clone)]
struct Informed {
    entity: EntitySelector,
    rewritten: bool,
}

impl From<EntitySelector> for Informed {
    fn from(entity: EntitySelector) -> Self {
        Self { entity, rewritten: false }
    }
}

impl Informed {
    fn route_id(&self) -> Option<&str> {
        filled(&self.entity.route_id)
    }

    fn stop_id(&self) -> Option<&str> {
        filled(&self.entity.stop_id)
    }
}

/// Un texte renseigné : le protobuf ne distingue guère l'absence du vide.
fn filled(text: &Option<String>) -> Option<&str> {
    text.as_deref().filter(|text| !text.is_empty())
}

/// L'empreinte d'une alerte telle que le flux la donne : son texte, sa cause et son effet, son impact,
/// son lien et sa gravité. Pas sa période d'impact, qui vient de l'analyse et se recalcule avec l'heure,
/// ni sa période de communication, qui ne dit rien de la perturbation elle-même. Deux relevés de même
/// empreinte disent la même chose.
///
/// Des empreintes sont en base (cf. `AlertCheck`) : leur forme ne doit pas bouger. C'est pourquoi un sens
/// que le flux tait s'y écrit 0 — ce que donnait l'ancien décodeur —, sauf sur une entité que nous avons
/// réécrite.
fn source_key(alert: &Alert, informed: &[Informed]) -> String {
    let texts = |text, unnamed: Option<&str>| -> Vec<Value> {
        let text = translations(text).iter();
        text.map(|translation| {
            json!([translation.language.as_deref().or(unnamed), translation.text.as_deref().unwrap_or("")])
        })
        .collect()
    };
    let informed: Vec<Value> = informed
        .iter()
        .map(|Informed { entity, rewritten }| {
            let direction_id = entity.direction_id.or((!rewritten).then_some(0));
            json!([filled(&entity.agency_id), filled(&entity.route_id), direction_id, filled(&entity.stop_id)])
        })
        .collect();
    let key = json!([
        texts(&alert.header_text, None),
        texts(&alert.description_text, None),
        alert.cause,
        alert.effect,
        informed,
        texts(&alert.url, Some("")),
        alert.severity_level,
    ]);
    BASE64.encode(Sha1::digest(key.to_string()))
}

/// L'alerte, ses lignes inconnues du GTFS rapportées à celle qui porte le même numéro dans un autre
/// réseau, quand il n'y en a qu'une — avec l'agence de ce réseau. Le flux de TCAR cite sous son propre
/// préfixe des lignes que le GTFS range chez un autre : « TCAR:26 » est « TNI:26 », « TCAR:530 »
/// « TNI:530 ». Sans cela, une alerte qui ne cite qu'elles ne garderait aucune ligne, et serait écartée.
///
/// Une ligne qu'aucun réseau ne porte, ou que plusieurs portent, reste telle quelle.
fn name_known_routes(informed: &mut [Informed], gtfs: &StaticGtfs) {
    let unknown =
        |informed: &Informed| informed.route_id().is_some_and(|route_id| !gtfs.route_directions.contains_key(route_id));
    if !informed.iter().any(unknown) {
        return;
    }

    let mut by_suffix: FxHashMap<&str, Vec<&Id>> = FxHashMap::default();
    for route_id in gtfs.route_directions.keys() {
        by_suffix.entry(local_id(route_id)).or_default().push(route_id);
    }

    for informed in informed.iter_mut().filter(|informed| unknown(informed)) {
        let suffix = informed.route_id().map(local_id).unwrap_or_default();
        let Some([route_id]) = by_suffix.get(suffix).map(Vec::as_slice) else { continue };
        informed.entity.route_id = Some(route_id.to_string());
        if filled(&informed.entity.agency_id).is_some() {
            informed.entity.agency_id = Some(gtfs.networks.of(route_id).to_owned());
        }
        informed.rewritten = true;
    }
}

/// Routes touchées par l'alerte. On ne retient que celles que notre GTFS connaît, seules exploitables
/// en aval.
fn network_routes(informed: &[Informed], gtfs: &StaticGtfs) -> Set<Id> {
    let known = informed.iter().filter_map(|informed| gtfs.route_directions.get_key_value(informed.route_id()?));
    known.map(|(route_id, _)| route_id.clone()).collect()
}

fn route_context(route_id: &Id, gtfs: &StaticGtfs) -> AlertRouteContext {
    AlertRouteContext {
        route_id: route_id.clone(),
        // Le nom commercial, celui que cite le texte : l'identifiant (« TCAR:91 » pour la T1) ferait
        // prendre au modèle la T1 pour la F1 (« TCAR:01 »).
        short_name: gtfs.route_names.get(route_id).cloned().unwrap_or_else(|| local_id(route_id).to_owned()),
        directions: gtfs.route_directions.get(route_id).cloned().unwrap_or_default(),
    }
}

/// Numéro d'info trafic porté par un identifiant d'entité du flux d'alertes
/// (« 00000000-0000-0000-0000-000000022467 » → « 22467 »). Les numéros déclarés dans `SERVED_STOPS`
/// passent par la même moulinette, qu'ils soient écrits nus ou en entier.
pub fn alert_number(alert_id: &str) -> &str {
    let tail = alert_id.rsplit('-').next().unwrap_or(alert_id);
    let number = tail.trim_start_matches('0');
    if number.starts_with(|first: char| first.is_ascii_digit()) {
        return number;
    }
    // Rien que des zéros, ou suivis d'autre chose qu'un chiffre : le dernier zéro en est un.
    &tail[(tail.len() - number.len()).saturating_sub(1)..]
}

/// Pose une info trafic d'accessibilité sur les quais de la station qu'elle concerne : un ascenseur ou
/// un escalator en panne ne touche pas toute la ligne, mais une station — et le flux amont ne cite que
/// la ligne.
///
/// La station est celle que le texte cite EN PREMIER, titre puis description. Le titre la nomme
/// toujours d'emblée (« INFO ASCENSEURS THEATRE DES ARTS VERS BOULINGRIN HS »), quand la description
/// l'omet parfois pour ne citer que la direction du quai (« l'escalator permettant de descendre sur le
/// quai direction Boulingrin ») : chercher dans la description seule y verrait Boulingrin.
///
/// Seuls comptent les quais des lignes que l'alerte cite, dans les deux sens et sur tous leurs tracés :
/// l'équipement dessert la station, pas un sens de circulation, et une station de métro partage son nom
/// avec les arrêts de bus voisins, qui n'y sont pour rien.
fn add_accessibility_stops(informed: &mut Vec<Informed>, route_ids: &Set<Id>, text: &str, gtfs: &StaticGtfs) {
    // Libellé de station → ses quais sur les lignes citées, chacun avec l'agence que l'alerte donne à
    // sa ligne.
    let mut stations: Map<&str, Map<&Id, &str>> = Map::default();
    for route_id in route_ids {
        let entity = informed.iter().find(|informed| informed.route_id() == Some(&**route_id));
        let agency_id = entity
            .and_then(|informed| filled(&informed.entity.agency_id))
            .unwrap_or_else(|| gtfs.networks.of(route_id));
        let patterns = gtfs.route_patterns.get(route_id).into_iter().flat_map(|directions| directions.values());
        for stop in patterns.flatten().flat_map(|pattern| pattern.stops.iter()) {
            if let Some(label) = gtfs.stop_names.get(&stop.stop_id) {
                stations.entry(label).or_default().insert(&stop.stop_id, agency_id);
            }
        }
    }

    // Un libellé à rallonge se cite par l'une de ses parties : « Palais de Justice » pour
    // « Palais de Justice - Gisèle Halimi ».
    let mut cited: Option<(usize, &Map<&Id, &str>)> = None;
    for (label, stop_ids) in &stations {
        for name in std::iter::once(*label).chain(label.split(" - ")) {
            let Some(position) = stop_name_position(name, text) else { continue };
            if cited.is_none_or(|(known, _)| position < known) {
                cited = Some((position, stop_ids));
            }
        }
    }

    let already_cited =
        |stop_id: &str| informed.iter().any(|known| known.stop_id() == Some(stop_id) && known.route_id().is_none());
    let added: Vec<Informed> = cited
        .into_iter()
        .flat_map(|(_, stop_ids)| stop_ids)
        .filter(|(stop_id, _)| !already_cited(stop_id))
        .map(|(stop_id, agency_id)| Informed {
            entity: EntitySelector {
                agency_id: Some((*agency_id).to_owned()),
                stop_id: Some(stop_id.to_string()),
                ..Default::default()
            },
            rewritten: true,
        })
        .collect();
    informed.extend(added);
}

/// L'alerte, ses arrêts fusionnés ou éclatés remplacés par ceux que le GTFS connaît encore (cf.
/// `canonical_stop_ids`). Un arrêt éclaté l'est en tous ses quais, sans égard à la ligne ni au sens :
/// l'info trafic parle de l'arrêt, pas d'un quai qu'une ligne y dessert. Pour la même raison, un arrêt
/// que certaines courses desservent à un autre quai s'étend à ces quais-là.
fn with_canonical_stops(informed: Vec<Informed>, gtfs: &StaticGtfs) -> Vec<Informed> {
    let replaced = |stop_id: &str| {
        gtfs.merged_stops.contains_key(stop_id)
            || gtfs.split_stops.contains_key(stop_id)
            || gtfs.platform_targets.contains_key(stop_id)
    };
    if !informed.iter().any(|informed| informed.stop_id().is_some_and(replaced)) {
        return informed;
    }

    let expanded = informed.into_iter().flat_map(|informed| match informed.stop_id() {
        None => vec![informed],
        Some(stop_id) => canonical_stop_ids(gtfs, stop_id)
            .into_iter()
            .map(|stop_id| Informed {
                entity: EntitySelector { stop_id: Some(stop_id), ..informed.entity.clone() },
                rewritten: true,
            })
            .collect(),
    });
    expanded.collect()
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::network::Networks;

    #[test]
    fn the_number_is_the_tail_without_its_zeros() {
        assert_eq!(alert_number("00000000-0000-0000-0000-000000022467"), "22467");
        assert_eq!(alert_number("315"), "315");
        assert_eq!(alert_number("000"), "0");
        assert_eq!(alert_number("C-7"), "7");
        assert_eq!(alert_number("00a"), "0a");
    }

    #[test]
    fn a_single_network_keeps_its_alerts_and_the_periods_of_the_source() {
        let source = || SourceAlert {
            id: "7".into(),
            periods: vec![AlertPeriod { start: Some("2026-12-21T08:45".into()), ..Default::default() }],
            ..Default::default()
        };
        let read = |networks| read_alerts([source()], &StaticGtfs::new(networks), None);
        // Sans ligne connue, rien ne dit à quel réseau elle est
        assert!(read(Networks::Prefixed).entities.is_empty());

        let mut alerts = ServiceAlerts::new(&[]);
        let mut cache = AnalysisCache::default();
        alerts.receive(read(Networks::Single("LIA")), &cache);
        assert!(alerts.entities()[0].networks.contains("LIA"));
        assert_eq!(alerts.entities()[0].periods, Some(source().periods));
        assert!(alerts.analyzed(1, &mut cache, &StaticGtfs::new(Networks::Single("LIA"))));
        assert_eq!(alerts.alerts[0].periods, source().periods);
    }
}

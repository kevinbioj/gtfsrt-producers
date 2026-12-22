//! Ce qui se saisit d'une perturbation : modifications, arrêts provisoires, réglages d'une info trafic.

use serde::{Deserialize, Serialize};

use super::bounds::SegmentBounds;
use crate::ai::analyze_alert::AlertPeriod;
use crate::gtfs_rt::alert_text::AlertText;
use crate::utils::collections::{Id, Map};
use crate::utils::geometry::Coordinates;

/// Une étiquette, pour classer les modifications dans la liste.
#[derive(Clone, Debug, PartialEq, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct Label {
    pub label_id: i64,
    pub name: String,
    pub color: String,
}

/// Une info trafic créée à la main : quand, depuis quand elle est publiée (`None` : brouillon, ou
/// dépubliée), et quand elle se dépubliera d'elle-même (`None` : jamais). Elle reste au feed tant
/// qu'elle est publiée.
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct CustomAlert {
    pub created_at: i64,
    pub published_at: Option<i64>,
    pub unpublish_at: Option<i64>,
}

/// Un arrêt provisoire : un point de report qui n'existe dans aucun GTFS, et que l'on publie.
#[derive(Clone, Debug, PartialEq, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct ProvisionalStop {
    /// L'identifiant publié, « PROV:<n> ». Il ne se réattribue jamais.
    pub stop_id: String,
    #[serde(flatten)]
    pub fields: ProvisionalStopFields,
}

impl ProvisionalStop {
    pub fn coordinates(&self) -> Coordinates {
        Coordinates { latitude: self.fields.latitude, longitude: self.fields.longitude }
    }
}

/// Ce qui se saisit d'un arrêt provisoire : tout, sauf son identifiant.
#[derive(Clone, Debug, PartialEq, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct ProvisionalStopFields {
    pub name: String,
    pub latitude: f64,
    pub longitude: f64,
    /// Le code affiché aux voyageurs (`stop_code`), saisi librement ; `None` : aucun.
    pub stop_code: Option<String>,
    /// La description (`stop_desc`), saisie librement ; `None` : aucune.
    pub description: Option<String>,
    /// La zone tarifaire, une `area_id` du GTFS publiée comme `zone_id` ; `None` : aucune.
    pub zone_id: Option<String>,
    /// La station du GTFS (`location_type` = 1) à laquelle il se rattache ; `None` : aucune.
    pub parent_station: Option<String>,
    /// L'accessibilité en fauteuil, codée comme `wheelchair_boarding` — 0 : inconnue ; 1 : accessible ;
    /// 2 : inaccessible.
    pub wheelchair_boarding: i64,
    /// Le quai ou la voie (`platform_code`), saisi librement ; `None` : aucun.
    pub platform_code: Option<String>,
}

/// Un arrêt que la déviation dessert à la place des arrêts supprimés.
#[derive(Clone, Debug, PartialEq, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct DetourStop {
    /// Un quai du GTFS, ou un arrêt provisoire (« PROV:<n> ») — la déviation ne fait que désigner.
    pub stop_id: String,
    /// Secondes écoulées depuis l'arrivée à l'arrêt de référence — l'arrêt desservi juste AVANT la
    /// borne amont, comme le veut `ReplacementStop.travel_time_to_stop`. La suite doit être
    /// strictement croissante ; c'est la seule contrainte contrôlée à la saisie.
    ///
    /// La valeur peut être NÉGATIVE, pour un arrêt que la course atteint avant l'arrêt de référence —
    /// le cas d'une déviation qui quitte l'itinéraire en amont du premier arrêt supprimé. La
    /// spécification ne les prévoit que lorsque la référence est le premier arrêt de la course ;
    /// l'interface le signale sans l'interdire, l'exploitant sachant seul par où passe son véhicule.
    ///
    /// Il appartient à la déviation, et non à l'arrêt : un même arrêt de report n'est pas atteint au
    /// bout du même temps dans les deux sens.
    ///
    /// L'arrêt de référence peut CHANGER à la publication : lorsqu'un autre tronçon le supprime, les
    /// deux sont fusionnés en une seule `Modification` et ces temps sont recomptés depuis la référence
    /// de celle-là, d'après l'horaire théorique de chaque course (cf. `merge_overlaps`).
    pub travel_time: i64,
}

/// Un tronçon dévié : les arrêts qu'il supprime, ceux qu'il dessert à la place, et par où le véhicule
/// passe. C'est très exactement une `Modification` du GTFS-RT, et une modification en porte autant
/// qu'elle dévie la ligne en d'endroits distincts — deux chantiers sur le même axe ne font pas un
/// seul détour.
#[derive(Clone, Debug, Default, PartialEq, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct DetourSegment {
    /// Premier arrêt de la plage, borne comprise. Toujours publié comme `start_stop_selector` : lorsque
    /// la plage ne supprime rien, c'est la modification de tracé seul, dont le délai propagé part de
    /// l'arrêt qui le suit (cf. `removes_stops`).
    pub start_stop_id: Option<String>,
    /// Dernier arrêt de la plage, borne incluse — `end_stop_selector`. Facultatif : sans lui, la plage
    /// court jusqu'au dernier arrêt de chaque course, et le tronçon ne supprime rien — un tracé repris
    /// ou une course rallongée (cf. `removes_stops`).
    pub end_stop_id: Option<String>,
    /// Secondes à répercuter sur tous les horaires suivant la modification.
    pub propagated_delay: i64,
    /// Le bout de la course que le tracé remplace, s'il en remplace un : « start », la course part de
    /// son premier point ; « end », elle s'achève à son dernier. Rien de l'itinéraire ne s'y raccorde
    /// alors, quand bien même le tracé y toucherait. `None` : le raccord se lit de la géométrie (cf.
    /// `splice_shape`).
    pub terminus: Option<DetourTerminus>,
    pub stops: Vec<DetourStop>,
    /// Les points cliqués, et pour chacun le mode de la jambe qui le suit. C'est le PLAN DE MONTAGE du
    /// tracé, conservé pour pouvoir le reprendre ; rien en aval ne le regarde.
    pub waypoints: Vec<DetourWaypoint>,
    /// Le tracé publié, aplati. Il est calculé par l'interface — elle seule sait ce que le routage a
    /// rendu — et rangé tel quel : le reconstruire ici demanderait le graphe routier, qui peut être
    /// absent, et reconstruire le graphe déplacerait alors en silence un tracé déjà publié.
    pub path: Vec<Coordinates>,
}

impl DetourSegment {
    pub fn bounds(&self) -> SegmentBounds<'_> {
        SegmentBounds { start_stop_id: self.start_stop_id.as_deref(), end_stop_id: self.end_stop_id.as_deref() }
    }
}

/// Un point de passage, et le mode de la jambe qui le SUIT. La dernière ne suit rien.
#[derive(Clone, Copy, Debug, PartialEq, Serialize)]
pub struct DetourWaypoint {
    pub latitude: f64,
    pub longitude: f64,
    pub mode: DetourLegMode,
}

/// Le bout de la course qu'un tracé remplace : son début, ou sa fin.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum DetourTerminus {
    Start,
    End,
}

/// Accrochée aux rues d'OpenStreetMap, ou tirée droit d'un point de passage au suivant.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum DetourLegMode {
    Route,
    Free,
}

/// Une période saisie, bornes au format « AAAA-MM-JJ » ou « AAAA-MM-JJTHH:MM » — celui des périodes
/// d'info trafic, qui se jaugent de la même façon (cf. `is_active`). Son début est toujours donné ; sans
/// fin, elle est ouverte. Avec une tranche horaire, elle ne vaut que celle-ci, chaque jour de ses dates.
pub type SavedPeriod = AlertPeriod;

/// Une modification — une déviation : ses tronçons, ses arrêts supprimés, ses courses annulées —, telle
/// qu'elle a été saisie. Elle ne porte ni période ni info trafic à elle : elle vaut tant que l'une des
/// infos trafic auxquelles elle est associée est en vigueur, ou qu'on l'a activée à la main (cf.
/// `index_modifications`).
#[derive(Clone, Debug, PartialEq)]
pub struct Modification {
    pub uid: i64,
    pub route_id: Id,
    pub direction_id: i64,
    /// Une description courte, pour la reconnaître dans la liste. Rien n'en est publié ; `None` : aucune.
    pub description: Option<String>,
    /// Les tracés empruntés visés (cf. `RoutePattern`), ou aucun pour les viser tous. La modification
    /// ne touche que les courses de ces tracés — ses tronçons comme ses arrêts supprimés.
    pub pattern_ids: Vec<Id>,
    /// Les quais supprimés, fût-ce aucun.
    pub removed_stop_ids: Vec<Id>,
    /// Activée à la main : rien d'automatique ne l'éteint, elle vaut jusqu'à ce qu'on la désactive.
    pub manual: bool,
    /// Les infos trafic auxquelles elle est associée, par numéro.
    pub alert_numbers: Vec<String>,
    /// Ses périodes propres, par info trafic associée : elle vaut alors pendant celles-ci, et non
    /// pendant celles de l'info trafic — tant que celle-ci est effective. Sans entrée : celles de l'info
    /// trafic. Une liste vide vaut tant que l'info trafic est au flux.
    pub alert_periods: Map<String, Vec<SavedPeriod>>,
    /// Ses étiquettes (cf. [`Label`]), par identifiant. Rien n'en est publié.
    pub label_ids: Vec<i64>,
    /// Plus elle est élevée, plus la déviation l'emporte : active, elle écrase celles de priorité
    /// moindre qui touchent les mêmes courses. 0 par défaut.
    pub priority: i64,
    pub created_at: i64,
    /// Date du dernier enregistrement, en secondes epoch — c'est le `last_modified_time` publié.
    pub updated_at: i64,
    /// Les tronçons déviés, dans l'ordre où la course les rencontre.
    pub segments: Vec<DetourSegment>,
    /// Les courses qu'elle annule, sur sa ligne, dans son sens et sur ses tracés, chaque jour où elle vaut
    /// — que son info trafic en annule d'autres ou non.
    pub trip_sets: Vec<ModificationTripSet>,
}

/// Un ensemble de courses qu'une modification annule : celles de sa ligne et de son sens (cf. [`TripSet`]).
#[derive(Clone, Debug, PartialEq, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct ModificationTripSet {
    pub set_id: i64,
    pub enabled: bool,
    pub selection: TripSelection,
}

/// Ce que l'on saisit d'un ensemble de courses d'une modification : tout, sauf son identifiant.
#[derive(Clone, Debug, PartialEq)]
pub struct ModificationTripSetInput {
    pub enabled: bool,
    pub selection: TripSelection,
}

/// Ce qu'un enregistrement porte : tout ce qui se saisit, d'un bloc.
#[derive(Clone, Debug, Default)]
pub struct ModificationInput {
    pub description: Option<String>,
    pub pattern_ids: Vec<Id>,
    pub removed_stop_ids: Vec<Id>,
    pub segments: Vec<DetourSegment>,
    pub priority: i64,
    pub trip_sets: Vec<ModificationTripSetInput>,
}

/// Une course désignée par son départ : le quai et l'horaire de son premier arrêt, en secondes depuis
/// le minuit de la journée de service. Avec la ligne et le sens, c'est la clé de course du GTFS (cf.
/// `course_key`) : toutes les versions de la course, une par service, en relèvent.
#[derive(Clone, Debug, PartialEq, Eq, Hash, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct Departure {
    pub stop_id: Id,
    pub departure: i64,
}

/// Les courses d'un ensemble : celles dont le départ tombe dans une tranche horaire — heure locale,
/// secondes depuis minuit, bornes comprises ; `None` l'une et l'autre : toute la journée ; une fin
/// avant le début passe minuit —, ou des départs choisis un à un.
#[derive(Clone, Debug, PartialEq, Serialize)]
#[serde(tag = "kind", rename_all = "lowercase")]
pub enum TripSelection {
    Range { from: Option<i64>, to: Option<i64> },
    Departures { departures: Vec<Departure> },
}

/// Un ensemble de courses qu'une info trafic annule, sur une ligne et dans un sens, chaque jour où elle
/// vaut. Décoché, il n'annule rien : on le garde sous la main sans le défaire.
///
/// Les annulations appartiennent à l'info trafic, et non à une modification : quelles courses supprimer
/// change à chaque GTFS, et ne vaut que le temps d'une perturbation.
#[derive(Clone, Debug, PartialEq, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct TripSet {
    pub set_id: i64,
    pub route_id: Id,
    pub direction_id: i64,
    pub enabled: bool,
    pub selection: TripSelection,
}

/// Ce qui se saisit d'un ensemble : tout, sauf son identifiant.
#[derive(Clone, Debug, PartialEq)]
pub struct TripSetInput {
    pub route_id: Id,
    pub direction_id: i64,
    pub enabled: bool,
    pub selection: TripSelection,
}

/// Un arrêt dont on corrige ce qu'en lit l'analyse, sur une ligne et dans un sens : supprimé, ou
/// desservi, quoi qu'en dise l'IA.
#[derive(Clone, Debug, PartialEq, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct SkipOverride {
    pub route_id: Id,
    pub direction_id: i64,
    pub stop_id: Id,
    pub removed: bool,
}

/// Ce qui se réécrit de l'alerte republiée : son titre, sa description, sa cause et son effet (les noms
/// des énumérations du GTFS-RT, « CONSTRUCTION », « DETOUR »…), son lien, son image et le texte
/// alternatif de celle-ci. `None` : ceux du flux. Pour le lien, l'image et son texte alternatif, `""` :
/// aucun, quoi que porte le flux.
#[derive(Clone, Debug, Default, PartialEq, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct AlertOverrides {
    pub header_text: Option<String>,
    pub description_text: Option<String>,
    pub cause: Option<String>,
    pub effect: Option<String>,
    /// Le lien (`url`), en https:// ou http://.
    pub url: Option<String>,
    /// L'adresse de l'image (`image`), en https://.
    pub image_url: Option<String>,
    /// Ce que montre l'image (`image_alternative_text`).
    pub image_alternative_text: Option<String>,
}

/// Une entité touchée par une info trafic, comme le GTFS-RT la désigne (`EntitySelector`) : une agence
/// seule, une ligne — dans un sens ou les deux —, ou un arrêt. `None` : le champ n'est pas renseigné.
#[derive(Clone, Debug, Default, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "camelCase", default)]
pub struct ImpactEntity {
    pub agency_id: Option<String>,
    pub route_id: Option<String>,
    pub direction_id: Option<i64>,
    pub stop_id: Option<String>,
}

/// L'impact réécrit d'une info trafic, et l'empreinte de l'impact reçu sur lequel il a été fait.
#[derive(Clone, Debug, PartialEq)]
pub struct ImpactOverride {
    pub entities: Vec<ImpactEntity>,
    pub basis: String,
}

/// Ce qui se règle d'une info trafic : masquée, elle n'a plus aucun effet et n'est plus republiée ;
/// avec des périodes saisies, ce sont elles qui valent, et non celles de l'analyse (`None` : celles de
/// l'analyse) ; ce qui se réécrit de l'alerte republiée. Par défaut : ceux d'une info trafic que rien
/// n'a touchée.
#[derive(Clone, Debug, Default, PartialEq)]
pub struct AlertSettings {
    pub hidden: bool,
    pub periods: Option<Vec<SavedPeriod>>,
    pub overrides: AlertOverrides,
    /// Le texte reçu sur lequel titre et description ont été réécrits, tel qu'il se lit (cf.
    /// `readable_alert_text`) ; `None` : aucune réécriture, ou une base encore inconnue.
    pub text_basis: Option<AlertText>,
    /// Ce que l'analyse lisait quand les périodes ont été saisies (cf. [`PeriodsBasis`]) ; `None` :
    /// aucune saisie, ou une base encore inconnue.
    pub periods_basis: Option<PeriodsBasis>,
    /// L'impact réécrit ; `None` : celui du flux.
    pub impact: Option<ImpactOverride>,
    /// Marquée traitée ; `None` : à traiter.
    pub checked: Option<AlertCheck>,
}

/// Quand une info trafic a été traitée, et l'empreinte de l'alerte reçue alors.
#[derive(Clone, Debug, PartialEq)]
pub struct AlertCheck {
    pub at: i64,
    pub basis: String,
}

/// Le texte reçu, tel qu'il se lit (cf. `readable_alert_text`), et les périodes que l'analyse y lisait,
/// quand les périodes d'une info trafic ont été saisies. La saisie affinait cette lecture-là : que le
/// réseau change son texte pour en annoncer la fin — « reprise du parcours normal dès le … » —, et
/// elle ne vaut plus (cf. `record_alerts`).
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct PeriodsBasis {
    pub text: AlertText,
    pub periods: Vec<AlertPeriod>,
}

/// Tout ce qui s'enregistre d'une info trafic d'un bloc, masquage excepté : il se bascule à part, et
/// tout de suite.
#[derive(Clone, Debug, Default)]
pub struct AlertSettingsInput {
    pub overrides: AlertOverrides,
    pub periods: Option<Vec<SavedPeriod>>,
    pub skip_stops: Vec<SkipOverride>,
    /// Les sens — ligne et sens — dont on ignore toutes les suppressions de l'analyse ; les corrections
    /// restent.
    pub ignored_scopes: Vec<(Id, i64)>,
    pub trip_sets: Vec<TripSetInput>,
    pub modification_uids: Vec<i64>,
    /// Les périodes propres des modifications associées, par uid (cf. [`Modification::alert_periods`]).
    /// Sans entrée : celles de l'info trafic.
    pub modification_periods: Map<i64, Vec<SavedPeriod>>,
    pub impact: Option<ImpactOverride>,
    /// Quand une info trafic créée à la main se dépubliera d'elle-même, en secondes epoch ; `None` :
    /// jamais. Sans objet pour celles du flux.
    pub unpublish_at: Option<i64>,
}

/// Un trio info trafic × ligne × sens : c'est à cette maille que s'ignorent les suppressions de l'IA.
pub type Scope = (String, Id, i64);

/// L'identifiant publié d'un arrêt provisoire. Sans réseau : un arrêt de report peut servir aux lignes
/// de plusieurs d'entre eux.
pub fn provisional_stop_id(stop_uid: i64) -> String {
    format!("PROV:{stop_uid}")
}

/// Le numéro d'un arrêt provisoire d'après son identifiant publié, ou `None` si ce n'en est pas un.
pub fn provisional_stop_uid(stop_id: &str) -> Option<i64> {
    number_after("PROV:", stop_id)
}

/// Le numéro d'une info trafic créée à la main. Le flux amont numérote les siennes en chiffres seuls :
/// le préfixe les tient à l'écart.
pub fn custom_alert_number(custom_id: i64) -> String {
    format!("P{custom_id}")
}

/// L'identifiant d'une info trafic créée à la main d'après son numéro, ou `None` si ce n'en est pas une.
pub fn custom_alert_id(alert_number: &str) -> Option<i64> {
    number_after("P", alert_number)
}

fn number_after(prefix: &str, id: &str) -> Option<i64> {
    let digits = id.strip_prefix(prefix)?;
    if digits.bytes().all(|byte| byte.is_ascii_digit()) { digits.parse().ok() } else { None }
}

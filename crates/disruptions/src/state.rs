//! L'état des perturbations d'un réseau, et ce qui s'en publie.
use std::sync::Arc;

use anyhow::Result;
use gtfsrt_common::gtfs_rt::{
    Alert, Cause, Effect, FeedEntity, LocalizedImage, TranslatedImage, TranslatedString, Translation,
};
use rustc_hash::{FxHashMap, FxHashSet};
use tokio::sync::Notify;

use crate::ai::analyze_alert::AnalysisCache;
use crate::config::{ALERT_CACHE_PATH, DETOURS_DB_PATH, ServedStop};
use crate::detours::build_entities::build_detour_entities;
use crate::detours::impact::{canonical_impact, entity_selector, impact_key, informed_entities};
use crate::detours::itinerary::DetourItineraries;
use crate::detours::line_cartridges::LineCartridges;
use crate::detours::model::{AlertSettings, ImpactEntity};
use crate::detours::modifications::ModificationIndex;
use crate::detours::store::DetourStore;
use crate::gtfs_rt::alert_periods::{PublishedPeriods, custom_published_periods, published_periods};
use crate::gtfs_rt::alert_text::image_media_type;
use crate::gtfs_rt::service_alerts::{AlertEntity, ServiceAlerts, republished_alert_id};
use crate::gtfs_rt::static_gtfs::StaticGtfs;
use crate::utils::collections::Map;
use crate::utils::time::now_seconds;

/// Le logo d'un réseau, en tête de son administration.
#[derive(Clone, Copy)]
pub enum Logo {
    Url(&'static str),
    Image { media_type: &'static str, content: &'static [u8] },
}

/// Ce que dit le champ `active_period` des infos trafic : la spécification le déprécie, mais c'est encore le seul que
/// lisent bien des consommateurs.
#[derive(Clone, Copy, Debug, PartialEq)]
pub enum ActivePeriod {
    /// Quand l'info s'affiche, comme la spécification le veut.
    Communication,
    /// Quand la perturbation a cours.
    Impact,
}

/// Ce qui est propre à un réseau.
#[derive(Clone, Copy)]
pub struct Settings {
    /// Le nom sous lequel l'administration se présente. Celui du réseau principal, si le GTFS en décrit plusieurs.
    pub name: &'static str,
    pub logo: Logo,
    /// Là où s'ouvre une carte qui n'a rien d'autre à montrer : latitude, longitude.
    pub center: [f64; 2],
    /// Les sections que le générateur ajoute à l'administration, telles que l'interface les nomme dans ses adresses :
    /// « missed-trips », « timeline », « vehicles ».
    pub sections: &'static [&'static str],
    pub active_period: ActivePeriod,
    /// Les consignes de lecture données à l'IA : chaque réseau rédige ses infos trafic à sa façon. Leur analyse
    /// ne tourne que si `ANTHROPIC_API_KEY` est renseignée.
    pub alert_prompt: &'static str,
    /// Quais desservis malgré l'info trafic qui les annonce supprimés.
    pub served_stops: &'static [ServedStop],
}

pub struct Disruptions {
    pub settings: Settings,
    pub gtfs: Arc<StaticGtfs>,
    gtfs_imported_at: i64,

    pub store: DetourStore,
    pub alerts: ServiceAlerts,
    pub analysis_cache: AnalysisCache,
    // Les modifications se rebâtissent à chaque relevé d'infos trafic, et après chaque saisie : c'est
    // ce qui tient à jour celles qui valent, et les arrêts à sauter — ceux que l'IA lit comme ceux des
    // déviations. Le premier relevé attend le réseau, l'index est donc là avant lui — les modifications ne
    // dépendent pas du flux, et n'ont pas à disparaître de l'interface tant qu'il n'a pas répondu.
    pub modification_index: ModificationIndex,
    pub cartridges: LineCartridges,

    /// Les entités des déviations déclarées : elles dépendent des journées de service et du GTFS statique, pas de
    /// l'instant de la requête. Rangées par réseau (cf. [`build_detour_entities`]).
    entities: Map<String, Vec<FeedEntity>>,
    /// L'itinéraire de chaque course que ces entités déclarent modifiée, jour par jour : c'est sur lui que
    /// se situent les véhicules déviés.
    pub itineraries: DetourItineraries,

    /// Une dépublication programmée a pu être saisie, déplacée ou retirée.
    pub unpublication_changed: Arc<Notify>,
}

impl Disruptions {
    /// Rouvre la base des modifications, et rebâtit ce qui en découle.
    pub fn open(settings: Settings, gtfs: StaticGtfs) -> Result<Self> {
        let mut disruptions = Self {
            settings,
            gtfs: Arc::new(gtfs),
            gtfs_imported_at: now_seconds(),
            store: DetourStore::open(DETOURS_DB_PATH)?,
            alerts: ServiceAlerts::new(settings.served_stops),
            analysis_cache: AnalysisCache::load(ALERT_CACHE_PATH),
            modification_index: ModificationIndex::default(),
            cartridges: LineCartridges::default(),
            entities: Map::default(),
            itineraries: DetourItineraries::default(),
            unpublication_changed: Arc::default(),
        };
        disruptions.reindex();
        Ok(disruptions)
    }

    /// Remplace le GTFS publié : tout ce qui le lit suit au relevé suivant.
    pub fn replace_gtfs(&mut self, gtfs: StaticGtfs) {
        self.gtfs = Arc::new(gtfs);
        self.gtfs_imported_at = now_seconds();
        println!("✓ Static GTFS updated (new version published).");
    }

    pub fn gtfs_imported_at(&self) -> i64 {
        self.gtfs_imported_at
    }

    /// Rebâtit les modifications et les infos trafic résolues (cf. [`ModificationIndex`]).
    pub fn reindex(&mut self) {
        let Self { modification_index, store, gtfs, alerts, .. } = self;
        if let Err(cause) = modification_index.reindex(store, gtfs, &alerts.alerts, now_seconds()) {
            eprintln!("✘ Failed to index modifications: {cause:#}");
        }
    }

    // --- Déviations

    /// Réassemble les entités des déviations déclarées. À appeler à chaque relevé des trip updates — les journées de
    /// service tournent, les courses finissent de circuler — et juste après un enregistrement depuis
    /// l'interface, pour que ce qu'on vient de saisir soit dans le feed suivant.
    ///
    /// `missed` dit d'une course (cf. `trip_run`) que le générateur la publie supprimée.
    ///
    /// Une déclaration incomplète ou une shape qui ne se recoud pas se traduit par des entités en moins, jamais
    /// par un feed en échec.
    pub fn rebuild_entities(&mut self, missed: impl Fn(&str) -> bool, now: i64) {
        let built = build_detour_entities(
            &self.gtfs,
            &self.modification_index.modifications,
            &self.modification_index.cancel_index,
            missed,
            &self.store.provisional_stops,
            now,
        );
        self.entities = built.entities;
        self.itineraries = built.itineraries;
    }

    /// Les modifications à émettre. Un arrêt provisoire que désignent deux réseaux figure sous chacun : il
    /// ne sort qu'une fois.
    pub fn published_entities<'a>(&'a self, networks: &[&str]) -> Vec<&'a FeedEntity> {
        let mut known = FxHashSet::default();
        let entities = networks.iter().filter_map(|network| self.entities.get(*network)).flatten();
        entities.filter(|entity| known.insert(entity.id.as_deref())).collect()
    }

    // --- Infos trafic

    /// Une info trafic telle que le flux la donne.
    pub fn received_alert(&self, alert_number: &str) -> Option<&Alert> {
        self.alerts.entities().iter().find(|entity| entity.alert_number == alert_number).map(|entity| &entity.alert)
    }

    /// Le réseau d'une entité touchée : son agence, à défaut celui de sa ligne ou de son arrêt.
    fn network_of_entity<'a>(&self, entity: &'a ImpactEntity) -> &'a str {
        let cited = entity.route_id.as_deref().or(entity.stop_id.as_deref()).unwrap_or("");
        entity.agency_id.as_deref().unwrap_or(self.gtfs.networks.of(cited))
    }

    /// Les infos trafic à émettre : celles qui citent une ligne des réseaux demandés — celles du flux, puis
    /// celles créées à la main. Elles ont leur propre endpoint, et la racine les reprend avec tout le reste ;
    /// `/trip-updates` ne les porte pas — le `service_alert_id` de ses modifications y cite alors une info
    /// trafic absente, le champ ne valant que renvoi.
    pub fn published_alerts(&self, networks: &[&str]) -> Vec<FeedEntity> {
        let cited =
            |alert_number: &str, known: &FxHashSet<String>| match &self.store.alert_settings(alert_number).impact {
                None => networks.iter().any(|network| known.contains(*network)),
                Some(impact) => impact.entities.iter().any(|entity| networks.contains(&self.network_of_entity(entity))),
            };

        let received = self.alerts.entities().iter();
        let received = received.filter(|entity| cited(&entity.alert_number, &entity.networks));
        let custom = self.custom_alert_entities().into_iter();
        let custom = custom.filter(|(alert_number, _)| cited(alert_number, &FxHashSet::default()));
        received.filter_map(|entity| self.republished(entity)).chain(custom.map(|(_, entity)| entity)).collect()
    }

    /// Une info trafic telle qu'elle se republie : dépubliée, elle ne l'est pas du tout ; ses périodes
    /// active, de communication et d'impact se déduisent de celles de l'analyse (cf. `published_periods`), ou de
    /// celles saisies s'il y en a — ce sont aussi elles qui décident de ce qu'elle active (cf.
    /// `ResolvedAlert.periods`). Son texte, sa cause et son effet réécrits remplacent ceux du flux ;
    /// l'analyse, elle, a lu le texte reçu.
    fn republished(&self, entity: &AlertEntity) -> Option<FeedEntity> {
        let settings = self.store.alert_settings(&entity.alert_number);
        if settings.hidden {
            return None;
        }

        let mut alert = entity.alert.clone();
        let periods = settings.periods.as_ref().or(entity.periods.as_ref()).map(Vec::as_slice);
        let published = published_periods(periods, &entity.alert.communication_period, now_seconds());
        self.dated(published).apply(&mut alert);
        apply_settings(&mut alert, settings, &self.received_impact(&entity.alert));
        Some(FeedEntity { id: Some(entity.id.clone()), alert: Some(alert.into()), ..Default::default() })
    }

    /// Les infos trafic créées à la main et publiées, telles qu'elles sortent : tout ce qu'elles disent a
    /// été saisi, et elles restent au feed tant qu'elles sont publiées (cf. `custom_published_periods`). Une
    /// sans impact ne sort pas : GTFS-RT veut au moins une entité touchée — la publication l'exige déjà.
    /// Une dont la dépublication programmée est échue ne sort plus, même dans l'instant qui précède celui où
    /// elle se dépublie (cf. `unpublish_alerts`).
    fn custom_alert_entities(&self) -> Vec<(&str, FeedEntity)> {
        let now = now_seconds();
        let resolved = self.modification_index.alerts.values().filter(|resolved| {
            resolved.custom && !resolved.hidden && resolved.unpublish_at.is_none_or(|unpublish_at| unpublish_at > now)
        });
        resolved
            .filter_map(|resolved| {
                let published_at = resolved.published_at?;
                let settings = self.store.alert_settings(&resolved.alert_number);
                settings.impact.as_ref().filter(|impact| !impact.entities.is_empty())?;

                let mut alert = Alert::default();
                let published = custom_published_periods(&resolved.periods, published_at, resolved.unpublish_at, now);
                self.dated(published).apply(&mut alert);
                apply_settings(&mut alert, settings, &[]);
                let id = Some(republished_alert_id(&resolved.alert_number));
                Some((
                    resolved.alert_number.as_str(),
                    FeedEntity { id, alert: Some(alert.into()), ..Default::default() },
                ))
            })
            .collect()
    }

    /// Les périodes d'une info trafic, la période active disant ce que veut le réseau (cf. [`ActivePeriod`]).
    fn dated(&self, mut periods: PublishedPeriods) -> PublishedPeriods {
        if self.settings.active_period == ActivePeriod::Impact && !periods.impact_period.is_empty() {
            periods.active_period = periods.impact_period.clone();
        }
        periods
    }

    /// L'impact qu'une info trafic reçoit du flux, sous sa forme canonique : celle que l'on republie, et à
    /// laquelle se compare un impact réécrit.
    pub fn received_impact(&self, alert: &Alert) -> Vec<ImpactEntity> {
        canonical_impact(&informed_entities(&alert.informed_entity), &self.gtfs)
    }

    /// Abandonne les impacts réécrits des infos trafic dont le flux a changé l'impact (cf.
    /// `drop_stale_impacts`) — l'impact reçu étant celui que l'on republierait sans réécriture.
    pub(crate) fn drop_stale_settings(&mut self) -> Result<()> {
        let entities = self.alerts.entities();
        let impacts: FxHashMap<&str, String> = entities
            .iter()
            .map(|entity| (entity.alert_number.as_str(), impact_key(&self.received_impact(&entity.alert))))
            .collect();
        let dropped = self.store.drop_stale_impacts(&impacts)?;

        // Une alerte traitée qui change à la source est à reprendre.
        let keys = entities.iter().map(|entity| (entity.alert_number.as_str(), entity.source_key.as_str())).collect();
        let unchecked = self.store.drop_stale_checks(&keys)?;
        if !unchecked.is_empty() {
            println!("➔ Alerts {}: source changed, back to unchecked.", unchecked.join(", "));
        }

        if !dropped.is_empty() {
            println!("➔ Alerts {}: received impact changed, rewritten impact dropped.", dropped.join(", "));
            self.reindex();
        }
        Ok(())
    }

    /// La dépublication programmée la plus proche des infos trafic créées à la main, en secondes epoch.
    pub fn next_unpublication(&self) -> Option<i64> {
        self.store.custom_alerts.values().filter_map(|alert| alert.unpublish_at).min()
    }

    /// Repasse en brouillon les infos trafic créées à la main dont l'échéance est passée. Faux s'il n'y en a pas.
    pub(crate) fn unpublish_due(&mut self) -> Result<bool> {
        let unpublished = self.store.unpublish_due(now_seconds())?;
        if unpublished.is_empty() {
            return Ok(false);
        }
        println!("➔ Alerts {}: scheduled unpublication reached, unpublished.", unpublished.join(", "));
        self.reindex();
        Ok(true)
    }
}

/// Pose sur une alerte ce qui s'en réécrit : son texte, sa cause, son effet, son lien, son image et son
/// impact. Un lien, une image ou un texte alternatif réécrits à vide retirent ceux du flux. Réécrit ou
/// non, l'impact sort sous sa forme canonique : une ligne citée dans tous ses sens n'y figure qu'une
/// fois, sans sens (cf. `canonical_impact`).
fn apply_settings(alert: &mut Alert, settings: &AlertSettings, received: &[ImpactEntity]) {
    let overrides = &settings.overrides;
    let french = || Some("fr".to_owned());
    let translated = |text: &String| {
        let translation = vec![Translation { text: Some(text.clone()), language: french() }];
        Some(TranslatedString { translation })
    };
    let cleared = |text: &String| if text.is_empty() { None } else { translated(text) };

    if let Some(text) = &overrides.header_text {
        alert.header_text = translated(text);
    }
    if let Some(text) = &overrides.description_text {
        alert.description_text = translated(text);
    }
    if let Some(cause) = overrides.cause.as_deref().and_then(Cause::from_name) {
        alert.cause = Some(cause.into());
    }
    if let Some(effect) = overrides.effect.as_deref().and_then(Effect::from_name) {
        alert.effect = Some(effect.into());
    }
    if let Some(url) = &overrides.url {
        alert.url = cleared(url);
    }
    if let Some(url) = &overrides.image_url {
        // La saisie l'a contrôlé : une image sans type connu n'a pas pu s'enregistrer.
        alert.image = image_media_type(url).map(|media_type| {
            let media_type = Some(media_type.to_owned());
            let image = LocalizedImage { url: Some(url.clone()), media_type, language: french() };
            Box::new(TranslatedImage { localized_image: vec![image] })
        });
    }
    if let Some(text) = &overrides.image_alternative_text {
        alert.image_alternative_text = cleared(text);
    }

    let impact = settings.impact.as_ref().map_or(received, |impact| &impact.entities);
    alert.informed_entity = impact.iter().map(entity_selector).collect();
}

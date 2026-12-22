//! Les infos trafic republiées : celles du flux, réécrites s'il y a lieu, et celles créées à la main.
use anyhow::Result;
use rustc_hash::{FxHashMap, FxHashSet};

use super::{ALL_NETWORKS, Producer};
use crate::detours::impact::{canonical_impact, entity_selector, impact_key, informed_entities};
use crate::detours::model::{AlertSettings, ImpactEntity};
use crate::gtfs_rt::alert_periods::{custom_published_periods, published_periods};
use crate::gtfs_rt::alert_text::image_media_type;
use crate::gtfs_rt::proto::{
    Alert, CAUSE, EFFECT, FeedEntity, LocalizedImage, TranslatedImage, TranslatedString, Translation,
};
use crate::gtfs_rt::service_alerts::{AlertEntity, AlertsSnapshot, republished_alert_id};
use crate::gtfs_rt::track_changes::Digest;
use crate::utils::network::network_of;
use crate::utils::time::now_seconds;

impl Producer {
    /// Publie un relevé d'infos trafic, sans attendre son analyse.
    pub fn receive_alerts(&mut self, snapshot: AlertsSnapshot) {
        self.alerts.receive(snapshot, &self.analysis_cache);
        self.stamp_alerts();
    }

    /// Retient l'analyse du relevé `revision`, et rebâtit ce qui en dépend. Faux s'il n'est plus le relevé
    /// courant : c'est alors celui-ci qu'il reste à analyser.
    pub fn alerts_analyzed(&mut self, revision: u64) -> bool {
        if !self.alerts.analyzed(revision, &mut self.analysis_cache, &self.gtfs) {
            return false;
        }
        self.reindex();
        self.stamp_alerts();
        true
    }

    /// Les infos trafic à émettre : celles qui citent une ligne des réseaux demandés — celles du flux, puis
    /// celles créées à la main. Elles ont leur propre endpoint, et la racine les reprend avec tout le reste ;
    /// `/trip-updates` ne les porte pas — le `service_alert_id` de ses modifications y cite alors une info
    /// trafic absente, le champ ne valant que renvoi.
    pub fn published_alerts(&self, networks: &[&str]) -> Vec<FeedEntity> {
        let cited =
            |alert_number: &str, known: &FxHashSet<String>| match &self.store.alert_settings(alert_number).impact {
                None => networks.iter().any(|network| known.contains(*network)),
                Some(impact) => impact.entities.iter().any(|entity| networks.contains(&network_of_entity(entity))),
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
        published_periods(periods, &entity.alert.communication_period, now_seconds()).apply(&mut alert);
        apply_settings(&mut alert, settings, &self.received_impact(&entity.alert));
        Some(FeedEntity { id: Some(entity.id.clone()), alert: Some(alert), ..Default::default() })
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
                custom_published_periods(&resolved.periods, published_at, resolved.unpublish_at, now).apply(&mut alert);
                apply_settings(&mut alert, settings, &[]);
                let id = Some(republished_alert_id(&resolved.alert_number));
                Some((resolved.alert_number.as_str(), FeedEntity { id, alert: Some(alert), ..Default::default() }))
            })
            .collect()
    }

    /// L'impact qu'une info trafic reçoit du flux, sous sa forme canonique : celle que l'on republie, et à
    /// laquelle se compare un impact réécrit.
    pub fn received_impact(&self, alert: &Alert) -> Vec<ImpactEntity> {
        canonical_impact(&informed_entities(&alert.informed_entity), &self.gtfs)
    }

    /// Date les infos trafic de chaque réseau, comme `stamp_trip_updates` les trip updates.
    pub(super) fn stamp_alerts(&mut self) {
        if let Err(cause) = self.drop_stale_settings() {
            eprintln!("✘ Failed to review alert settings: {cause:#}");
        }
        let now = now_seconds();
        self.generated_at.service_alerts = Some(now);
        for network in ALL_NETWORKS.iter() {
            let mut content = Digest::default();
            for entity in self.published_alerts(&[network]) {
                content.add("", &entity);
            }
            self.changes.stamp(&format!("service-alerts:{network}"), content, now);
        }
    }

    /// Abandonne les impacts réécrits des infos trafic dont le flux a changé l'impact (cf.
    /// `drop_stale_impacts`) — l'impact reçu étant celui que l'on republierait sans réécriture.
    fn drop_stale_settings(&mut self) -> Result<()> {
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

    /// Dépublie les infos trafic créées à la main dont l'échéance est passée : chacune sort du flux et repasse
    /// en brouillon (cf. `DetourStore::unpublish_due`), et ce qu'elle activait cesse.
    pub fn unpublish_due(&mut self) -> Result<()> {
        let unpublished = self.store.unpublish_due(now_seconds())?;
        if !unpublished.is_empty() {
            println!("➔ Alerts {}: scheduled unpublication reached, unpublished.", unpublished.join(", "));
            self.reindex();
            self.rebuild_detour_entities();
            self.stamp_trip_updates();
            self.stamp_alerts();
        }
        Ok(())
    }
}

/// Le réseau d'une entité touchée : son agence, à défaut celui de sa ligne ou de son arrêt.
fn network_of_entity(entity: &ImpactEntity) -> &str {
    let cited = entity.route_id.as_deref().or(entity.stop_id.as_deref()).unwrap_or("");
    entity.agency_id.as_deref().unwrap_or(network_of(cited))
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
    let valued =
        |names: &[(i64, &str)], name: &str| names.iter().find(|(_, known)| *known == name).map(|(value, _)| *value);

    if let Some(text) = &overrides.header_text {
        alert.header_text = translated(text);
    }
    if let Some(text) = &overrides.description_text {
        alert.description_text = translated(text);
    }
    if let Some(cause) = overrides.cause.as_deref().and_then(|name| valued(CAUSE, name)) {
        alert.cause = Some(cause);
    }
    if let Some(effect) = overrides.effect.as_deref().and_then(|name| valued(EFFECT, name)) {
        alert.effect = Some(effect);
    }
    if let Some(url) = &overrides.url {
        alert.url = cleared(url);
    }
    if let Some(url) = &overrides.image_url {
        // La saisie l'a contrôlé : une image sans type connu n'a pas pu s'enregistrer.
        alert.image = image_media_type(url).map(|media_type| TranslatedImage {
            localized_image: vec![LocalizedImage {
                url: Some(url.clone()),
                media_type: Some(media_type.to_owned()),
                language: french(),
            }],
        });
    }
    if let Some(text) = &overrides.image_alternative_text {
        alert.image_alternative_text = cleared(text);
    }

    let impact = settings.impact.as_ref().map_or(received, |impact| &impact.entities);
    alert.informed_entity = impact.iter().map(entity_selector).collect();
}

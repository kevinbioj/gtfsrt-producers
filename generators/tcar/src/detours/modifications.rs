use std::cmp::Reverse;
use std::sync::Arc;

use anyhow::Result;
use rustc_hash::{FxHashMap, FxHashSet};
use serde::Serialize;

use super::bounds::{StopRange, patterns_of, range_on, targets};
use super::model::{AlertOverrides, Modification, TripSelection, TripSet};
use super::store::{Contents, DetourStore};
use crate::ai::analyze_alert::AlertPeriod;
use crate::gtfs_rt::alert_periods::{is_active, last_period_end};
use crate::gtfs_rt::service_alerts::AnalyzedAlert;
use crate::gtfs_rt::skipped_stops::{CancelEntry, CancelIndex, CancelWindow, SkipBucket, SkipIndex};
use crate::gtfs_rt::static_gtfs::{RoutePattern, StaticGtfs, course_key};
use crate::utils::collections::{Id, Map, Set};

/// Une info trafic telle que l'activation la voit : ce que le flux en dit, ce qu'on en a réglé, ce que
/// l'IA y lit, et les modifications qui lui sont associées.
#[derive(Clone, Debug)]
pub struct ResolvedAlert {
    /// L'identifiant d'entité du flux amont, que porte `service_alert_id` ; `None` faute de dernier relevé.
    pub alert_id: Option<String>,
    pub alert_number: String,
    pub header_text: String,
    /// Le texte de l'info trafic, en HTML brut.
    pub description_text: String,
    pub route_ids: Vec<Id>,
    /// Au flux amont en ce moment. Sinon, elle a été créée à la main (`custom`), ou elle n'est là que parce
    /// que des modifications lui restent associées.
    pub in_feed: bool,
    /// Créée à la main : rien du flux amont ne la concerne, tout en est saisi.
    pub custom: bool,
    /// Depuis quand une info trafic créée à la main est publiée ; `None` : brouillon, ou pas créée à la main.
    pub published_at: Option<i64>,
    /// Quand une info trafic créée à la main se dépubliera d'elle-même ; `None` : jamais, ou pas créée à la main.
    pub unpublish_at: Option<i64>,
    /// Dépubliée (brouillon, pour une info trafic créée à la main) : sans aucun effet, et plus republiée.
    pub hidden: bool,
    /// Au flux ou créée à la main, et publiée : ses périodes, et elles seules, décident de ce qu'elle active.
    pub effective: bool,
    /// Les périodes saisies, sinon celles de l'analyse.
    pub periods: Arc<[AlertPeriod]>,
    /// Celles de l'analyse, saisies ou non.
    pub analysis_periods: Vec<AlertPeriod>,
    pub periods_overridden: bool,
    /// Effective, et l'une de ses périodes couvre l'instant de l'indexation.
    pub active: bool,
    /// Les suppressions d'arrêts que l'IA lit, ligne par ligne et sens par sens, et ce qu'on en a corrigé.
    pub ai_skips: Vec<AiSkip>,
    /// Les modifications qui lui sont associées.
    pub modification_uids: Vec<i64>,
    /// Les ensembles de courses qu'elle annule, chaque jour où elle vaut.
    pub trip_sets: Vec<TripSet>,
    /// Ce qui se réécrit de l'alerte republiée.
    pub overrides: AlertOverrides,
    /// Première apparition : l'ordre chronologique.
    pub first_seen_at: i64,
}

/// Des quais supprimés sur une ligne et dans un sens : ceux que lit l'IA — sauf si le sens est ignoré —,
/// corrigés arrêt par arrêt. Ils sautent tant que l'info trafic vaut, sauf remplacés par une déviation
/// associée sur cette ligne et dans ce sens : c'est alors elle qui dit quels arrêts sont supprimés.
#[derive(Clone, Debug)]
pub struct AiSkip {
    pub route_id: Id,
    pub direction_id: i64,
    /// Ce que lit l'analyse.
    pub ai_stop_ids: Vec<Id>,
    /// Les corrections : quai → supprimé (vrai) ou desservi (faux).
    pub overrides: Map<Id, bool>,
    /// Ce qui saute, corrections faites.
    pub stop_ids: Set<Id>,
    pub ignored: bool,
    /// Les déviations associées qui portent la même ligne et le même sens.
    pub replaced_by: Vec<i64>,
}

/// Une info trafic associée, telle qu'une modification la cite. `active` : effective, et l'une des
/// périodes de la modification à son titre — les siennes propres, sinon celles de l'info trafic —
/// couvre l'instant de l'indexation.
#[derive(Clone, Debug, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct AlertLink {
    pub alert_number: String,
    pub header_text: String,
    pub in_feed: bool,
    pub custom: bool,
    pub hidden: bool,
    pub active: bool,
    /// La modification a, au titre de cette info trafic, ses périodes propres.
    pub periods_overridden: bool,
}

/// Une modification telle que tout le reste la voit : ce qui a été saisi (`record`), et ce que ses infos
/// trafic associées — ou son activation à la main — en font.
#[derive(Clone, Debug)]
pub struct ResolvedModification {
    /// Ce qui a été saisi, tel quel.
    pub record: Arc<Modification>,
    /// Ses infos trafic associées, au flux ou non.
    pub alerts: Vec<AlertLink>,
    /// L'info trafic que cite son `service_alert_id` : la première associée qui est en vigueur, à défaut
    /// la première effective ; `None` s'il n'y en a aucune.
    pub alert_id: Option<String>,
    /// Aucune, donc sans fin, pour une modification activée à la main ; sinon la réunion, sur ses infos
    /// trafic effectives, de ses périodes propres à chacune ou à défaut des périodes de celle-ci — sans
    /// fin dès que l'une de ces listes est vide.
    pub periods: Arc<[AlertPeriod]>,
    /// Vrai lorsqu'elle vaut à l'instant de l'indexation.
    pub active: bool,
    /// Ne publie rien — ni tronçon, ni arrêt sauté, ni course annulée : ni activée à la main, ni associée à
    /// une info trafic effective.
    pub silent: bool,
    /// La période de communication de ses trip modifications, en secondes epoch : de son dernier
    /// enregistrement à la fin de sa dernière période, exclue — `None` si rien ne la borne. Ce n'est
    /// que pendant celle-ci qu'elles sortent dans le feed, pour les courses qui passent pendant l'une
    /// des périodes (cf. `build_detour_entities`).
    pub communication: Communication,
    /// Ses tronçons écrasés à l'instant de l'indexation : rang du tronçon → tracés sur lesquels un
    /// tronçon plus prioritaire, actif, en recouvre la plage (cf. `resolve_overrides`).
    pub overridden: Map<usize, Set<Id>>,
    /// Les quais supprimés.
    pub removed_stop_ids: Arc<Set<Id>>,
}

impl ResolvedModification {
    pub fn uid(&self) -> i64 {
        self.record.uid
    }
}

/// Une période de communication, en secondes epoch ; `end` est exclue, `None` : sans fin.
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct Communication {
    pub start: i64,
    pub end: Option<i64>,
}

/// Les modifications et les infos trafic résolues, les arrêts à sauter et les courses à annuler —
/// rebâtis d'un bloc.
///
/// [`ModificationIndex::reindex`] est purement local : il relit la dernière analyse et la base, sans
/// toucher au réseau ni rappeler l'IA. Il se rejoue donc à chaque relevé d'infos trafic comme après
/// chaque saisie.
#[derive(Default)]
pub struct ModificationIndex {
    /// Les modifications, par uid.
    pub modifications: Map<i64, ResolvedModification>,
    /// Les infos trafic du flux, et celles qui l'ont quitté en gardant des modifications associées, par numéro.
    pub alerts: Map<String, ResolvedAlert>,
    /// Les quais à sauter dans les trip updates, chacun avec ses périodes (cf. `SkipBucket`).
    pub skip_index: SkipIndex,
    /// Les courses à annuler, par clé de course ou par tranche horaire.
    pub cancel_index: CancelIndex,
}

impl ModificationIndex {
    pub fn reindex(
        &mut self,
        store: &mut DetourStore,
        gtfs: &StaticGtfs,
        alerts: &[AnalyzedAlert],
        now: i64,
    ) -> Result<()> {
        store.record_alerts(alerts, now)?;
        *self = index_modifications(alerts, store, gtfs, now);
        Ok(())
    }
}

/// Résout les infos trafic, puis les modifications, et en tire les arrêts à sauter et les courses à
/// annuler.
///
/// Une info trafic sortie du flux n'active plus rien : ses associations restent en base, et elle reste
/// listée d'après son dernier relevé tant qu'il lui en reste — le réseau remplace souvent une info
/// trafic par une autre, sous un autre numéro, avant la fin de la perturbation, et il n'y a alors qu'à
/// associer la nouvelle.
///
/// La priorité départage les tronçons qui se recouvrent (cf. `resolve_overrides`) : une déviation qui
/// en recouvre une autre le temps d'un chantier l'emporte, sans que les deux se replient l'une dans
/// l'autre. Le reste de la modification écrasée — ses autres tronçons, ses arrêts supprimés ailleurs, ses
/// courses annulées — continue de s'appliquer.
///
/// Ce départage-ci se fait à l'instant de l'indexation : il dit à l'interface ce qui est écrasé en ce
/// moment, et borne les arrêts sautés des trip updates. Les trip modifications, publiées des jours à
/// l'avance, le refont course par course (cf. `yield_to_priority`).
fn index_modifications(current: &[AnalyzedAlert], store: &Contents, gtfs: &StaticGtfs, now: i64) -> ModificationIndex {
    let live: FxHashSet<&str> = current.iter().map(|alert| alert.alert_number.as_str()).collect();
    let mut associated: FxHashMap<&str, Vec<&Modification>> = FxHashMap::default();
    for record in store.modifications.values() {
        for alert_number in &record.alert_numbers {
            associated.entry(alert_number).or_default().push(record);
        }
    }

    let mut alerts: Map<String, ResolvedAlert> = Map::default();
    let mut resolve = |alert: &AnalyzedAlert, in_feed: bool, custom: bool| {
        let settings = store.alert_settings(&alert.alert_number);
        let associated = associated.get(alert.alert_number.as_str()).map_or(&[][..], Vec::as_slice);
        let periods: Arc<[AlertPeriod]> = settings.periods.as_ref().unwrap_or(&alert.periods).as_slice().into();
        let effective = (in_feed || custom) && !settings.hidden;
        // Un impact réécrit dit à lui seul quelles lignes l'info trafic touche.
        let route_ids = match &settings.impact {
            None => alert.route_ids.clone(),
            Some(impact) => {
                let cited = impact.entities.iter().filter_map(|entity| entity.route_id.as_deref());
                let known = cited.filter_map(|route_id| gtfs.route_directions.get_key_value(route_id));
                let route_ids: Set<Id> = known.map(|(route_id, _)| route_id.clone()).collect();
                route_ids.into_iter().collect()
            }
        };
        let custom_alert = store.custom_alerts.get(&alert.alert_number);
        let resolved = ResolvedAlert {
            alert_id: alert.alert_id.clone(),
            alert_number: alert.alert_number.clone(),
            header_text: alert.header_text.clone(),
            description_text: alert.description_text.clone(),
            route_ids,
            in_feed,
            custom,
            published_at: custom_alert.and_then(|alert| alert.published_at),
            unpublish_at: custom_alert.and_then(|alert| alert.unpublish_at),
            hidden: settings.hidden,
            effective,
            active: effective && is_active(&periods, now),
            periods,
            analysis_periods: alert.periods.clone(),
            periods_overridden: settings.periods.is_some(),
            ai_skips: ai_skips_of(alert, associated, store),
            modification_uids: associated.iter().map(|record| record.uid).collect(),
            trip_sets: store.alert_trip_sets(&alert.alert_number).to_vec(),
            overrides: settings.overrides.clone(),
            first_seen_at: store.alert_first_seen.get(&alert.alert_number).copied().unwrap_or(now),
        };
        alerts.insert(alert.alert_number.clone(), resolved);
    };

    // Celles du flux, puis celles créées à la main, puis celles qui ont quitté le flux et que des
    // modifications citent encore.
    for alert in current {
        resolve(alert, true, false);
    }
    for alert_number in store.custom_alerts.keys() {
        let overrides = &store.alert_settings(alert_number).overrides;
        // Rien n'est lu : tout ce qui vaut se saisit, et se trouve dans ses réglages.
        let alert = AnalyzedAlert {
            alert_id: Some(alert_number.clone()),
            alert_number: alert_number.clone(),
            header_text: overrides.header_text.clone().unwrap_or_default(),
            description_text: overrides.description_text.clone().unwrap_or_default(),
            ..Default::default()
        };
        resolve(&alert, false, true);
    }
    let cited: Set<&String> = store.modifications.values().flat_map(|record| &record.alert_numbers).collect();
    for alert_number in cited {
        if live.contains(alert_number.as_str()) || store.custom_alerts.contains_key(alert_number) {
            continue;
        }
        match store.alert_snapshots.get(alert_number) {
            Some(alert) => resolve(alert, false, false),
            None => {
                let header_text = store.alert_headers.get(alert_number).cloned().unwrap_or_default();
                let alert_number = alert_number.clone();
                resolve(&AnalyzedAlert { alert_number, header_text, ..Default::default() }, false, false);
            }
        }
    }

    let mut modifications: Map<i64, ResolvedModification> =
        store.modifications.iter().map(|(uid, record)| (*uid, resolve_modification(record, &alerts, now))).collect();

    let mut skip_index = SkipIndex::default();
    let mut cancel_index = CancelIndex::default();

    // Ce que l'info trafic porte elle-même — les suppressions de l'IA, ni ignorées ni remplacées, et les
    // courses annulées —, tant qu'elle est effective. Les annulations ne se jaugent pas maintenant mais
    // course par course, à son départ (cf. `is_cancelled`).
    for alert in alerts.values().filter(|alert| alert.effective) {
        for set in &alert.trip_sets {
            let entry = CancelEntry { pattern_ids: None, periods: alert.periods.clone() };
            push_cancellations(&mut cancel_index, &set.route_id, set.direction_id, set.enabled, &set.selection, &entry);
        }
        for skip in &alert.ai_skips {
            if !skip.replaced_by.is_empty() || skip.stop_ids.is_empty() {
                continue;
            }
            skip_index.entry(skip.route_id.clone()).or_default().push(SkipBucket {
                direction_id: skip.direction_id,
                pattern_ids: None,
                periods: alert.periods.clone(),
                stop_ids: Arc::new(skip.stop_ids.clone()),
            });
        }
    }

    let yielded = resolve_overrides(&mut modifications, gtfs);

    for modification in modifications.values() {
        // Muette, elle ne fait rien sauter ni n'annule rien. Hors période, si : ses arrêts ne sautent que
        // sur les courses qui passent à leurs bornes pendant l'une de ses périodes, et le feed porte les
        // vingt-quatre heures à venir.
        if modification.silent {
            continue;
        }
        let ResolvedModification { record, periods, removed_stop_ids, .. } = modification;
        let (route_id, direction_id) = (&record.route_id, record.direction_id);
        let pattern_ids =
            (!record.pattern_ids.is_empty()).then(|| Arc::new(record.pattern_ids.iter().cloned().collect()));

        // Ses annulations se jaugent course par course, comme celles des infos trafic, sur ses seuls tracés.
        // Aucun tronçon ne les écrase : une priorité départage des tracés, pas des services.
        let entry = CancelEntry { pattern_ids: pattern_ids.clone(), periods: periods.clone() };
        for set in &record.trip_sets {
            push_cancellations(&mut cancel_index, route_id, direction_id, set.enabled, &set.selection, &entry);
        }

        if removed_stop_ids.is_empty() {
            continue;
        }
        let bucket = |pattern_ids: Option<Arc<Set<Id>>>, stop_ids: Arc<Set<Id>>| SkipBucket {
            direction_id,
            pattern_ids,
            periods: periods.clone(),
            stop_ids,
        };
        let Some(ceded) = yielded.get(&record.uid) else {
            let bucket = bucket(pattern_ids, removed_stop_ids.clone());
            skip_index.entry(route_id.clone()).or_default().push(bucket);
            continue;
        };
        // Là où l'un de ses tronçons est écrasé, c'est la modification prioritaire qui dit quels
        // arrêts sont desservis : tracé par tracé, ses arrêts supprimés s'arrêtent à cette plage.
        for pattern in patterns_of(gtfs, route_id, direction_id, &record.pattern_ids) {
            let stop_ids = match ceded.get(&pattern.pattern_id) {
                None => removed_stop_ids.clone(),
                Some(zone) => {
                    Arc::new(removed_stop_ids.iter().filter(|stop_id| !zone.contains(*stop_id)).cloned().collect())
                }
            };
            if !stop_ids.is_empty() {
                let bucket = bucket(Some(Arc::new(Set::from_iter([pattern.pattern_id.clone()]))), stop_ids);
                skip_index.entry(route_id.clone()).or_default().push(bucket);
            }
        }
    }

    println!(
        "✓ {} modifications and {} alerts indexed ({} routes with skipped stops, {} cancelled departures, {} routes with cancelled ranges).",
        modifications.len(),
        alerts.len(),
        skip_index.len(),
        cancel_index.courses.len(),
        cancel_index.windows.len()
    );

    ModificationIndex { modifications, alerts, skip_index, cancel_index }
}

/// Ce que ses infos trafic associées — ou son activation à la main — font d'une modification.
fn resolve_modification(
    record: &Arc<Modification>,
    alerts: &Map<String, ResolvedAlert>,
    now: i64,
) -> ResolvedModification {
    let linked: Vec<&ResolvedAlert> = record.alert_numbers.iter().filter_map(|number| alerts.get(number)).collect();
    let effective: Vec<&ResolvedAlert> = linked.iter().copied().filter(|alert| alert.effective).collect();
    let silent = !record.manual && effective.is_empty();
    // Au titre d'une info trafic, ses périodes propres si elle en a, sinon celles de l'info trafic. Les
    // unes comme les autres ne valent que tant que l'info trafic est effective.
    let periods_for = |alert: &ResolvedAlert| -> Arc<[AlertPeriod]> {
        let own = record.alert_periods.get(&alert.alert_number);
        own.map_or_else(|| alert.periods.clone(), |periods| periods.as_slice().into())
    };
    let link_active = |alert: &ResolvedAlert| alert.effective && is_active(&periods_for(alert), now);
    // Une liste sans période vaut tant que l'info trafic est au flux : la réunion n'a alors plus de borne.
    let periods: Arc<[AlertPeriod]> = if record.manual || effective.iter().any(|alert| periods_for(alert).is_empty()) {
        Arc::default()
    } else {
        effective.iter().flat_map(|alert| periods_for(alert).to_vec()).collect()
    };

    let links = linked.iter().map(|alert| AlertLink {
        alert_number: alert.alert_number.clone(),
        header_text: alert.header_text.clone(),
        in_feed: alert.in_feed,
        custom: alert.custom,
        hidden: alert.hidden,
        active: link_active(alert),
        periods_overridden: record.alert_periods.contains_key(&alert.alert_number),
    });
    let cited = effective.iter().find(|alert| link_active(alert)).or(effective.first());

    ResolvedModification {
        alerts: links.collect(),
        alert_id: cited.and_then(|alert| alert.alert_id.clone()),
        active: !silent && is_active(&periods, now),
        silent,
        communication: Communication { start: record.updated_at, end: last_period_end(&periods) },
        periods,
        overridden: Map::default(),
        removed_stop_ids: Arc::new(record.removed_stop_ids.iter().cloned().collect()),
        record: record.clone(),
    }
}

/// Verse dans l'index un ensemble de courses d'une ligne et d'un sens, s'il est coché, valant `entry`.
fn push_cancellations(
    index: &mut CancelIndex,
    route_id: &Id,
    direction_id: i64,
    enabled: bool,
    selection: &TripSelection,
    entry: &CancelEntry,
) {
    if !enabled {
        return;
    }
    match selection {
        TripSelection::Range { from, to } => {
            let window = CancelWindow { entry: entry.clone(), from: *from, to: *to };
            index.windows.entry((route_id.clone(), direction_id)).or_default().push(window);
        }
        TripSelection::Departures { departures } => {
            for departure in departures {
                let key = course_key(route_id, direction_id, &departure.stop_id, departure.departure);
                index.courses.entry(key).or_default().push(entry.clone());
            }
        }
    }
}

/// Les suppressions d'arrêts d'une info trafic, par ligne et par sens : ce que lit l'analyse, et ce
/// qu'on en a corrigé. Une contribution « les deux sens » se dédouble : la maille d'une déviation, qui
/// peut la remplacer, est le sens. Un sens que l'analyse ne cite pas, mais où l'on a supprimé des
/// arrêts à la main, en est un aussi.
fn ai_skips_of(alert: &AnalyzedAlert, associated: &[&Modification], store: &Contents) -> Vec<AiSkip> {
    let mut by_scope: Map<(Id, i64), AiSkip> = Map::default();
    let new_skip = |route_id: &Id, direction_id: i64| AiSkip {
        route_id: route_id.clone(),
        direction_id,
        ai_stop_ids: Vec::new(),
        overrides: Map::default(),
        stop_ids: Set::default(),
        ignored: store.ignored_scopes.contains(&(alert.alert_number.clone(), route_id.clone(), direction_id)),
        replaced_by: associated
            .iter()
            .filter(|record| record.route_id == *route_id && record.direction_id == direction_id)
            .map(|record| record.uid)
            .collect(),
    };

    for contribution in &alert.contributions {
        let route_id = &contribution.route_id;
        let directions = contribution.direction_id.map_or(vec![0, 1], |direction_id| vec![direction_id]);
        for direction_id in directions {
            let skip =
                by_scope.entry((route_id.clone(), direction_id)).or_insert_with(|| new_skip(route_id, direction_id));
            for stop_id in &contribution.stop_ids {
                if !skip.ai_stop_ids.contains(stop_id) {
                    skip.ai_stop_ids.push(stop_id.clone());
                }
            }
        }
    }
    for correction in store.alert_skip_stops(&alert.alert_number) {
        let (route_id, direction_id) = (&correction.route_id, correction.direction_id);
        let skip = by_scope.entry((route_id.clone(), direction_id)).or_insert_with(|| new_skip(route_id, direction_id));
        skip.overrides.insert(correction.stop_id.clone(), correction.removed);
    }

    for skip in by_scope.values_mut() {
        if !skip.ignored {
            skip.stop_ids.extend(skip.ai_stop_ids.iter().cloned());
        }
        for (stop_id, removed) in &skip.overrides {
            if *removed {
                skip.stop_ids.insert(stop_id.clone());
            } else {
                skip.stop_ids.shift_remove(stop_id);
            }
        }
    }
    by_scope.into_values().collect()
}

/// La plage d'un tronçon sur un tracé : les rangs de ses deux bornes dans la suite de ses arrêts.
#[derive(Clone, Copy)]
struct Placement {
    uid: i64,
    rank: usize,
    priority: i64,
    range: StopRange,
}

/// Ce que des modifications cèdent à de plus prioritaires : uid → tracé → arrêts.
type Yielded = FxHashMap<i64, FxHashMap<Id, FxHashSet<Id>>>;

/// Tranche, tracé par tracé, entre les tronçons en vigueur qui se recouvrent — qui ont au moins un
/// arrêt de leur plage en commun sur un tracé qu'ils visent tous deux. Le plus prioritaire reste,
/// l'autre est écrasé sur ce tracé ; à priorité égale, ils restent tous deux, et la publication les
/// fusionne comme avant (cf. `merge_overlaps`). Un tronçon qui ne recouvre rien de plus prioritaire
/// n'est jamais touché, fût-il d'une modification dont un autre tronçon l'est.
///
/// On tranche du plus prioritaire au moins prioritaire, et seul un tronçon qui reste peut en écraser
/// un autre : un tronçon écrasé n'emporte pas avec lui ceux qu'il aurait recouverts.
///
/// Marque les tronçons écrasés sur leur modification (`overridden`), et rend, pour chaque modification
/// qui en a, les arrêts qu'elle cède sur chaque tracé : la plage de son tronçon écrasé et celle du
/// tronçon qui l'écrase, bout à bout.
fn resolve_overrides(modifications: &mut Map<i64, ResolvedModification>, gtfs: &StaticGtfs) -> Yielded {
    let mut yielded = Yielded::default();
    let mut groups: Map<(Id, i64), Vec<Arc<Modification>>> = Map::default();
    for ResolvedModification { record, .. } in modifications.values().filter(|modification| modification.active) {
        groups.entry((record.route_id.clone(), record.direction_id)).or_default().push(record.clone());
    }

    for ((route_id, direction_id), group) in groups {
        for pattern in patterns_of(gtfs, &route_id, direction_id, &[]) {
            let mut placements: Vec<Placement> =
                group.iter().flat_map(|record| placements_on(gtfs, record, pattern)).collect();
            placements.sort_by_key(|placement| Reverse(placement.priority));

            let mut kept: Vec<Placement> = Vec::new();
            for placement in placements {
                let wins =
                    |other: &&Placement| other.priority > placement.priority && other.range.overlaps(placement.range);
                let Some(winner) = kept.iter().find(wins) else {
                    kept.push(placement);
                    continue;
                };

                let overridden = &mut modifications[&placement.uid].overridden;
                overridden.entry(placement.rank).or_default().insert(pattern.pattern_id.clone());

                let zone = yielded.entry(placement.uid).or_default().entry(pattern.pattern_id.clone()).or_default();
                let from = placement.range.start.min(winner.range.start);
                let to = placement.range.end.max(winner.range.end);
                zone.extend(pattern.stops[from..=to].iter().map(|stop| stop.stop_id.clone()));
            }
        }
    }
    yielded
}

/// Deux modifications ont-elles des tronçons qui se recouvrent, sur un tracé qu'elles visent toutes
/// deux ? C'est là, et là seulement, que leur priorité départage — quelles que soient leurs périodes.
pub fn collides(a: &Modification, b: &Modification, gtfs: &StaticGtfs) -> bool {
    if a.route_id != b.route_id || a.direction_id != b.direction_id {
        return false;
    }
    patterns_of(gtfs, &a.route_id, a.direction_id, &a.pattern_ids).any(|pattern| {
        let theirs = placements_on(gtfs, b, pattern);
        placements_on(gtfs, a, pattern).iter().any(|mine| theirs.iter().any(|other| mine.range.overlaps(other.range)))
    })
}

/// Les plages des tronçons d'une modification sur un tracé : aucune s'il n'est pas visé, ni pour un
/// tronçon dont le tracé ne porte pas les deux bornes dans l'ordre — il ne s'y applique pas. Sans
/// borne aval, la plage va jusqu'au bout du tracé (cf. `range_on`).
fn placements_on(gtfs: &StaticGtfs, record: &Modification, pattern: &RoutePattern) -> Vec<Placement> {
    if !targets(&record.pattern_ids, &pattern.pattern_id) {
        return Vec::new();
    }
    let placements = record.segments.iter().enumerate().filter_map(|(rank, segment)| {
        let range = range_on(&pattern.stops, segment.bounds(), &gtfs.parent_stations)?;
        Some(Placement { uid: record.uid, rank, priority: record.priority, range })
    });
    placements.collect()
}

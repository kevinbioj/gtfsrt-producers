use std::ops::Deref;
use std::path::Path;
use std::sync::Arc;

use anyhow::Result;
use rusqlite::{Connection, Row, Transaction, params};
use rustc_hash::{FxHashMap, FxHashSet};

use super::model::*;
use super::schema::{MIGRATIONS, REBASED_CHECK};
use crate::ai::analyze_alert::{AlertPeriod, DailyWindow};
use crate::gtfs_rt::alert_periods::last_period_end;
use crate::gtfs_rt::alert_text::{AlertText, alert_text_change, readable_alert_text, same_alert_text};
use crate::gtfs_rt::service_alerts::AnalyzedAlert;
use crate::utils::collate::by_letters;
use crate::utils::collections::{Map, Set};
use crate::utils::geometry::Coordinates;
use crate::utils::sqlite;

/// Les modifications, telles qu'elles sont retenues d'un démarrage à l'autre, ce qui se règle des
/// infos trafic, et la base des arrêts provisoires.
///
/// Tout est relu en mémoire à l'ouverture, puis après chaque écriture : la boucle de publication lit
/// ainsi un instantané (cf. [`Contents`]), sans toucher à SQLite vingt fois par minute ni avoir de cache
/// à invalider. Le volume s'y prête — quelques dizaines de modifications, quelques centaines de points.
///
/// La base n'a qu'un écrivain, ce processus, et l'état du producteur ne se modifie que sous son verrou :
/// deux requêtes HTTP ne peuvent pas s'entrelacer au milieu d'une transaction. Le WAL ne sert donc pas à
/// départager des écrivains concurrents ; il évite qu'un arrêt brutal laisse la base en plan.
pub struct DetourStore {
    db: Connection,
    contents: Contents,
}

/// L'instantané de la base.
#[derive(Default)]
pub struct Contents {
    /// Les modifications, par uid.
    pub modifications: Map<i64, Arc<Modification>>,
    /// La base des arrêts provisoires, par identifiant publié.
    pub provisional_stops: Map<String, ProvisionalStop>,
    /// Les étiquettes, par identifiant, dans l'ordre de leurs noms.
    pub labels: Map<i64, Label>,
    /// Les infos trafic créées à la main, par numéro (« P1 »…).
    pub custom_alerts: Map<String, CustomAlert>,
    /// Les trios info trafic × ligne × sens dont on ignore les suppressions d'arrêts lues par l'IA.
    pub ignored_scopes: FxHashSet<Scope>,
    /// Numéro d'info trafic → premier relevé où elle a été vue, en secondes epoch.
    pub alert_first_seen: Map<String, i64>,
    /// Numéro d'info trafic → dernier titre relevé, qu'elle soit encore au flux ou non.
    pub alert_headers: Map<String, String>,
    /// Numéro d'info trafic → dernier relevé, analyse comprise, qu'elle soit encore au flux ou non.
    pub alert_snapshots: Map<String, Arc<AnalyzedAlert>>,
    settings: Map<String, AlertSettings>,
    skip_stops: FxHashMap<String, Vec<SkipOverride>>,
    trip_sets: FxHashMap<String, Vec<TripSet>>,
}

impl Contents {
    /// Ce qui a été réglé d'une info trafic : masquée, ou ses périodes saisies.
    pub fn alert_settings(&self, alert_number: &str) -> &AlertSettings {
        static DEFAULT: std::sync::LazyLock<AlertSettings> = std::sync::LazyLock::new(AlertSettings::default);
        self.settings.get(alert_number).unwrap_or(&DEFAULT)
    }

    /// Les arrêts dont on a corrigé ce qu'en lit l'analyse, pour une info trafic.
    pub fn alert_skip_stops(&self, alert_number: &str) -> &[SkipOverride] {
        self.skip_stops.get(alert_number).map_or(&[], Vec::as_slice)
    }

    /// Les ensembles de courses qu'une info trafic annule, chaque jour où elle vaut.
    pub fn alert_trip_sets(&self, alert_number: &str) -> &[TripSet] {
        self.trip_sets.get(alert_number).map_or(&[], Vec::as_slice)
    }

    fn associated_with<'a>(&'a self, alert_number: &'a str) -> impl Iterator<Item = i64> + 'a {
        let modifications = self.modifications.values();
        modifications
            .filter(move |modification| modification.alert_numbers.iter().any(|number| number == alert_number))
            .map(|modification| modification.uid)
    }
}

impl Deref for DetourStore {
    type Target = Contents;

    fn deref(&self) -> &Contents {
        &self.contents
    }
}

impl DetourStore {
    pub fn open(path: impl AsRef<Path>) -> Result<Self> {
        let path = path.as_ref();
        let db = sqlite::open(path, MIGRATIONS)?;

        let contents = Contents::read(&db)?;
        println!("✓ {} modifications restored from {}.", contents.modifications.len(), path.display());
        Ok(Self { db, contents })
    }

    fn reload(&mut self) -> Result<()> {
        self.contents = Contents::read(&self.db)?;
        Ok(())
    }

    /// Exécute `work` dans une transaction : tout ou rien, puis relit l'instantané.
    fn transaction<T>(&mut self, work: impl FnOnce(&Transaction, &Contents) -> Result<T>) -> Result<T> {
        let transaction = self.db.transaction()?;
        let result = work(&transaction, &self.contents)?;
        transaction.commit()?;
        self.reload()?;
        Ok(result)
    }

    /// Crée une info trafic à la main, en brouillon — non publiée —, avec tout ce qui s'en saisit, d'un
    /// bloc : rien n'en existe tant qu'elle n'est pas enregistrée une première fois. Ses périodes sont
    /// les siennes, fût-ce aucune : elle vaudra alors tant qu'elle sera publiée. Rend son numéro.
    pub fn create_custom_alert(&mut self, mut input: AlertSettingsInput, now_seconds: i64) -> Result<String> {
        input.periods.get_or_insert_default();
        self.transaction(|db, contents| {
            db.execute("INSERT INTO custom_alerts (created_at, published_at) VALUES (?, NULL)", [now_seconds])?;
            let alert_number = custom_alert_number(db.last_insert_rowid());
            db.execute(
                "INSERT INTO alert_first_seen (alert_number, first_seen_at, header_text, hidden, periods_overridden)
                 VALUES (?, ?, ?, 1, 1)",
                params![alert_number, now_seconds, input.overrides.header_text],
            )?;
            write_alert(db, contents, &alert_number, &input, now_seconds)?;
            Ok(alert_number)
        })
    }

    /// Crée une étiquette, et la pose d'emblée sur des modifications. Renvoie `None` si le nom est déjà
    /// pris, casse comprise.
    pub fn create_label(&mut self, name: &str, color: &str, uids: &[i64], now_seconds: i64) -> Result<Option<Label>> {
        // Comme la colonne, `COLLATE NOCASE` : « travaux » et « Travaux » sont une même étiquette.
        let lower = name.to_lowercase();
        if self.labels.values().any(|label| label.name.to_lowercase() == lower) {
            return Ok(None);
        }
        let label_id = self.transaction(|db, contents| {
            db.execute("INSERT INTO labels (name, color, created_at) VALUES (?, ?, ?)", (name, color, now_seconds))?;
            let label_id = db.last_insert_rowid();
            for uid in uids.iter().filter(|uid| contents.modifications.contains_key(*uid)) {
                db.execute("INSERT OR IGNORE INTO modification_labels (uid, label_id) VALUES (?, ?)", (uid, label_id))?;
            }
            Ok(label_id)
        })?;
        Ok(self.labels.get(&label_id).cloned())
    }

    /// Pose une étiquette sur des modifications, ou la leur retire. Elles ne sont pas réhorodatées :
    /// rien de ce qui est publié ne change. Renvoie faux pour une étiquette inconnue.
    pub fn set_label(&mut self, label_id: i64, uids: &[i64], assigned: bool) -> Result<bool> {
        if !self.labels.contains_key(&label_id) {
            return Ok(false);
        }
        self.transaction(|db, contents| {
            let sql = if assigned {
                "INSERT OR IGNORE INTO modification_labels (uid, label_id) VALUES (?, ?)"
            } else {
                "DELETE FROM modification_labels WHERE uid = ? AND label_id = ?"
            };
            for uid in uids.iter().filter(|uid| contents.modifications.contains_key(*uid)) {
                db.execute(sql, (uid, label_id))?;
            }
            Ok(true)
        })
    }

    /// Retient la première apparition des infos trafic du flux, et leur dernier relevé. Une info trafic
    /// déjà vue garde sa date : c'est l'ordre dans lequel elles sont arrivées, pas celui de leur
    /// dernier passage.
    ///
    /// Quand le texte reçu d'une info trafic s'écarte de celui sur lequel elle a été réécrite, sa
    /// réécriture — titre et description — saute, tout de suite : elle disait autre chose que ce
    /// qu'annonce désormais le réseau, et republier l'ancienne version serait pire que republier la
    /// nouvelle telle quelle. On la refait au besoin. La cause et l'effet réécrits, eux, restent.
    ///
    /// Les périodes saisies sautent, elles, quand le texte reçu change pour annoncer une fin : l'analyse
    /// y lit désormais une fin là où elle n'en lisait pas, ou une fin plus tôt que celle qu'elle lisait
    /// (cf. `PeriodsBasis`, `end_announced`). Rien d'autre ne les touche — un début déplacé, une fin
    /// repoussée, un texte retouché : la saisie reste, sur le nouveau texte désormais.
    ///
    /// Le texte se compare tel qu'il se lit (cf. `same_alert_text`) : un autre balisage de la même info
    /// n'est pas un nouveau texte. Le journal dit ce qui a changé, pour qu'une réécriture qui saute
    /// sans raison apparente se comprenne après coup.
    pub fn record_alerts(&mut self, alerts: &[AnalyzedAlert], now_seconds: i64) -> Result<()> {
        for alert in alerts {
            let number = alert.alert_number.as_str();
            let previous = self.contents.alert_snapshots.get(number).cloned();
            if self.alert_first_seen.contains_key(number) && previous.as_deref() == Some(alert) {
                continue;
            }

            let previous = previous.as_deref().unwrap_or(alert);
            let settings = self.contents.settings.entry(number.to_owned()).or_default();
            check_rewritten_text(&self.db, alert, previous, settings)?;
            check_entered_periods(&mut self.db, alert, previous, settings)?;

            let seen_at = *self.contents.alert_first_seen.entry(number.to_owned()).or_insert(now_seconds);
            self.db
                .prepare_cached(
                    "INSERT INTO alert_first_seen (alert_number, first_seen_at, header_text, snapshot) VALUES (?, ?, ?, ?)
                     ON CONFLICT (alert_number) DO UPDATE SET header_text = excluded.header_text, snapshot = excluded.snapshot",
                )?
                .execute((number, seen_at, &alert.header_text, serde_json::to_string(alert)?))?;
            self.contents.alert_headers.insert(number.to_owned(), alert.header_text.clone());
            self.contents.alert_snapshots.insert(number.to_owned(), Arc::new(alert.clone()));
        }
        Ok(())
    }

    /// Crée une modification, que rien n'active encore — vide, ou déjà saisie : l'éditeur crée d'un
    /// seul enregistrement ce qu'il a fait dessiner. Les associations données sont reprises.
    pub fn create(
        &mut self,
        route_id: &str,
        direction_id: i64,
        input: &ModificationInput,
        alert_numbers: &[String],
        now_seconds: i64,
    ) -> Result<Arc<Modification>> {
        let uid = self.transaction(|db, _| {
            db.execute(
                "INSERT INTO modifications (route_id, direction_id, description, priority, created_at, updated_at)
                 VALUES (?, ?, ?, ?, ?, ?)",
                (route_id, direction_id, &input.description, input.priority, now_seconds, now_seconds),
            )?;
            let uid = db.last_insert_rowid();
            write_modification(db, uid, input)?;
            for alert_number in alert_numbers {
                db.execute(
                    "INSERT OR IGNORE INTO modification_alerts (uid, alert_number) VALUES (?, ?)",
                    (uid, alert_number),
                )?;
            }
            Ok(uid)
        })?;
        Ok(self.modifications[&uid].clone())
    }

    /// Enregistre une modification, d'un bloc : la boucle de publication ne peut jamais en lire une
    /// dont les tronçons auraient été effacés mais pas encore réécrits.
    pub fn save(&mut self, uid: i64, input: &ModificationInput, now_seconds: i64) -> Result<Option<Arc<Modification>>> {
        if !self.modifications.contains_key(&uid) {
            return Ok(None);
        }
        self.transaction(|db, _| {
            db.execute(
                "UPDATE modifications SET description = ?, priority = ?, updated_at = ? WHERE uid = ?",
                (&input.description, input.priority, now_seconds, uid),
            )?;
            write_modification(db, uid, input)
        })?;
        Ok(self.modifications.get(&uid).cloned())
    }

    /// Efface des modifications, et tout ce qu'elles portent, associations comprises, par cascade.
    pub fn remove(&mut self, uids: &[i64]) -> Result<usize> {
        self.transaction(|db, _| {
            let mut changes = 0;
            for uid in uids {
                changes += db.execute("DELETE FROM modifications WHERE uid = ?", [uid])?;
            }
            Ok(changes)
        })
    }

    /// Active des modifications à la main, ou les désactive. Elles sont réhorodatées : c'est le début
    /// de leur période de communication, et leur `last_modified_time`.
    pub fn set_manual(&mut self, uids: &[i64], manual: bool, now_seconds: i64) -> Result<usize> {
        self.transaction(|db, _| {
            let mut changes = 0;
            for uid in uids {
                changes += db.execute(
                    "UPDATE modifications SET manual = ?, updated_at = ? WHERE uid = ? AND manual <> ?",
                    (manual, now_seconds, uid, manual),
                )?;
            }
            Ok(changes)
        })
    }

    /// Marque une info trafic traitée, sur l'alerte reçue dont `basis` est l'empreinte — ou la rend à
    /// traiter (`basis` nul). Renvoie faux pour une info trafic jamais relevée.
    pub fn set_alert_checked(&mut self, alert_number: &str, basis: Option<&str>, now_seconds: i64) -> Result<bool> {
        let Some(entry) = self.contents.settings.get_mut(alert_number) else { return Ok(false) };
        self.db.execute(
            "UPDATE alert_first_seen SET checked_at = ?, checked_basis = ? WHERE alert_number = ?",
            (basis.map(|_| now_seconds), basis, alert_number),
        )?;
        entry.checked = basis.map(|basis| AlertCheck { at: now_seconds, basis: basis.to_owned() });
        Ok(true)
    }

    /// Rend à traiter les infos trafic dont l'alerte reçue a changé depuis qu'on les a marquées traitées.
    /// `received` : numéro → empreinte de l'alerte reçue, pour celles du flux. Rend les numéros touchés.
    pub fn drop_stale_checks(&mut self, received: &FxHashMap<&str, &str>) -> Result<Vec<String>> {
        let mut stale = Vec::new();
        for (alert_number, entry) in &mut self.contents.settings {
            let (Some(checked), Some(key)) = (&mut entry.checked, received.get(alert_number.as_str())) else {
                continue;
            };
            if checked.basis == REBASED_CHECK {
                self.db.execute(
                    "UPDATE alert_first_seen SET checked_basis = ? WHERE alert_number = ?",
                    (key, alert_number),
                )?;
                checked.basis = (*key).to_owned();
            } else if checked.basis != *key {
                self.db.execute(
                    "UPDATE alert_first_seen SET checked_at = NULL, checked_basis = NULL WHERE alert_number = ?",
                    [alert_number],
                )?;
                entry.checked = None;
                stale.push(alert_number.clone());
            }
        }
        Ok(stale)
    }

    /// Abandonne les impacts réécrits dont l'impact reçu a changé depuis : ils corrigeaient un impact que
    /// le réseau a lui-même repris. `received` : numéro d'info trafic → empreinte de l'impact reçu (cf.
    /// `impact_key`), pour celles du flux. Rend les numéros dont la réécriture a sauté.
    pub fn drop_stale_impacts(&mut self, received: &FxHashMap<&str, String>) -> Result<Vec<String>> {
        let mut stale = Vec::new();
        for (alert_number, entry) in &mut self.contents.settings {
            let (Some(impact), Some(key)) = (&entry.impact, received.get(alert_number.as_str())) else { continue };
            if impact.basis == *key {
                continue;
            }
            self.db.execute(
                "UPDATE alert_first_seen SET impact_override = NULL, impact_basis = NULL WHERE alert_number = ?",
                [alert_number],
            )?;
            entry.impact = None;
            stale.push(alert_number.clone());
        }
        Ok(stale)
    }

    /// Dépublie une info trafic, ou la publie. Seule une info trafic déjà relevée ou créée se règle : il lui
    /// faut une ligne où le retenir. Renvoie faux sinon.
    pub fn set_alert_hidden(&mut self, alert_number: &str, hidden: bool, now_seconds: i64) -> Result<bool> {
        self.transaction(|db, _| {
            let changes =
                db.execute("UPDATE alert_first_seen SET hidden = ? WHERE alert_number = ?", (hidden, alert_number))?;
            if changes == 0 {
                return Ok(false);
            }
            // Une info trafic créée à la main est au feed depuis sa publication : c'est le début de sa
            // période de communication. Republiée, elle repart de là.
            if let Some(custom_id) = custom_alert_id(alert_number) {
                if hidden {
                    db.execute("UPDATE custom_alerts SET published_at = NULL WHERE custom_id = ?", [custom_id])?;
                } else {
                    db.execute(
                        "UPDATE custom_alerts SET published_at = COALESCE(published_at, ?) WHERE custom_id = ?",
                        [now_seconds, custom_id],
                    )?;
                }
            }
            Ok(true)
        })
    }

    /// Dépublie les infos trafic créées à la main dont la dépublication programmée est échue, comme on
    /// le ferait à la main (cf. `set_alert_hidden`) : elles repassent en brouillon. L'échéance s'oublie,
    /// brouillon ou non : passée, elle dépublierait aussitôt toute republication. Rend les numéros des
    /// infos trafic dépubliées.
    pub fn unpublish_due(&mut self, now_seconds: i64) -> Result<Vec<String>> {
        let is_due = |alert: &CustomAlert| alert.unpublish_at.is_some_and(|at| at <= now_seconds);
        if !self.custom_alerts.values().any(is_due) {
            return Ok(Vec::new());
        }
        self.transaction(|db, contents| {
            let mut unpublished = Vec::new();
            for (alert_number, alert) in contents.custom_alerts.iter().filter(|(_, alert)| is_due(alert)) {
                let custom_id = custom_alert_id(alert_number);
                db.execute("UPDATE custom_alerts SET unpublish_at = NULL WHERE custom_id = ?", [custom_id])?;
                if alert.published_at.is_none() {
                    continue;
                }
                db.execute("UPDATE alert_first_seen SET hidden = 1 WHERE alert_number = ?", [alert_number])?;
                db.execute("UPDATE custom_alerts SET published_at = NULL WHERE custom_id = ?", [custom_id])?;
                unpublished.push(alert_number.clone());
            }
            Ok(unpublished)
        })
    }

    /// Efface une info trafic, et tout ce qui s'en était réglé : ses périodes, ses arrêts corrigés, ses
    /// sens ignorés, ses courses annulées, ses associations. Les modifications qu'elle activait restent —
    /// détachées, et réhorodatées comme toute modification qui sort d'une association. Renvoie faux pour
    /// une info trafic jamais relevée.
    ///
    /// Revenue au flux, elle serait relevée comme neuve : c'est à l'appelant de ne l'effacer qu'une fois
    /// sortie (cf. la route d'administration).
    pub fn delete_alert(&mut self, alert_number: &str, now_seconds: i64) -> Result<bool> {
        if !self.alert_first_seen.contains_key(alert_number) {
            return Ok(false);
        }
        self.transaction(|db, contents| {
            touch(db, contents.associated_with(alert_number), now_seconds)?;
            for table in [
                "modification_alerts",
                "alert_periods",
                "alert_skip_stops",
                "dismissed_scopes",
                // Les départs suivent, par cascade.
                "alert_trip_sets",
                "alert_first_seen",
            ] {
                db.execute(&format!("DELETE FROM {table} WHERE alert_number = ?"), [alert_number])?;
            }
            if let Some(custom_id) = custom_alert_id(alert_number) {
                db.execute("DELETE FROM custom_alerts WHERE custom_id = ?", [custom_id])?;
            }
            Ok(true)
        })
    }

    /// Enregistre ce qui se règle d'une info trafic, d'un bloc : la boucle de publication ne la lit
    /// jamais à moitié réécrite. Seule une info trafic déjà relevée se règle — il lui faut une ligne où
    /// le retenir ; renvoie faux sinon.
    ///
    /// Les modifications qui entrent dans l'association ou en sortent, ou dont les périodes propres changent,
    /// sont réhorodatées : l'info trafic qu'elles citent, ou les périodes où elles valent, viennent de changer.
    pub fn save_alert(&mut self, alert_number: &str, input: &AlertSettingsInput, now_seconds: i64) -> Result<bool> {
        if !self.alert_first_seen.contains_key(alert_number) {
            return Ok(false);
        }
        self.transaction(|db, contents| write_alert(db, contents, alert_number, input, now_seconds))?;
        Ok(true)
    }

    /// Verse un arrêt provisoire dans la base. Il est aussitôt désignable par toutes les déviations.
    pub fn create_provisional_stop(
        &mut self,
        fields: &ProvisionalStopFields,
        now_seconds: i64,
    ) -> Result<ProvisionalStop> {
        let stop_id = self.transaction(|db, _| {
            db.execute(
                "INSERT INTO provisional_stops
                    (name, latitude, longitude, stop_code, description, zone_id, parent_station, wheelchair_boarding,
                     platform_code, created_at)
                 VALUES (?, ?, ?, ?, ?, ?, ?, ?, ?, ?)",
                params![
                    fields.name,
                    fields.latitude,
                    fields.longitude,
                    fields.stop_code,
                    fields.description,
                    fields.zone_id,
                    fields.parent_station,
                    fields.wheelchair_boarding,
                    fields.platform_code,
                    now_seconds
                ],
            )?;
            Ok(provisional_stop_id(db.last_insert_rowid()))
        })?;
        Ok(self.provisional_stops[&stop_id].clone())
    }

    /// Renomme, déplace ou redécrit un arrêt provisoire. Le changement vaut pour TOUTES les déviations
    /// qui le désignent : c'est le même arrêt sur le terrain, il n'a pas à être entretenu deux fois.
    pub fn update_provisional_stop(&mut self, stop_id: &str, fields: &ProvisionalStopFields) -> Result<bool> {
        let Some(uid) = provisional_stop_uid(stop_id) else { return Ok(false) };
        self.transaction(|db, _| {
            let changes = db.execute(
                "UPDATE provisional_stops
                 SET name = ?, latitude = ?, longitude = ?, stop_code = ?, description = ?, zone_id = ?,
                     parent_station = ?, wheelchair_boarding = ?, platform_code = ?
                 WHERE stop_uid = ?",
                params![
                    fields.name,
                    fields.latitude,
                    fields.longitude,
                    fields.stop_code,
                    fields.description,
                    fields.zone_id,
                    fields.parent_station,
                    fields.wheelchair_boarding,
                    fields.platform_code,
                    uid
                ],
            )?;
            Ok(changes > 0)
        })
    }

    /// Retire un arrêt provisoire de la base, et de toutes les modifications qui le désignent : le
    /// garder dans l'une d'elles laisserait dans le feed des `replacement_stops` pointant vers un
    /// arrêt que rien ne définit. Les temps de parcours des arrêts restants n'ont pas à être repris —
    /// une suite strictement croissante le reste une fois un terme ôté.
    ///
    /// Les modifications touchées sont réhorodatées : c'est leur `last_modified_time`, et elles
    /// viennent de changer. Renvoie leur nombre, ou `None` pour un arrêt inconnu.
    pub fn delete_provisional_stop(&mut self, stop_id: &str, now_seconds: i64) -> Result<Option<usize>> {
        let Some(uid) = provisional_stop_uid(stop_id) else { return Ok(None) };
        if !self.provisional_stops.contains_key(stop_id) {
            return Ok(None);
        }
        self.transaction(|db, contents| {
            let designates = |modification: &&Arc<Modification>| {
                modification.segments.iter().any(|segment| segment.stops.iter().any(|stop| stop.stop_id == stop_id))
            };
            let designating: Vec<i64> =
                contents.modifications.values().filter(designates).map(|modification| modification.uid).collect();
            touch(db, designating.iter().copied(), now_seconds)?;

            // Les rangs des arrêts restants gardent un trou là où il était : ils ne servent qu'à ordonner,
            // et le prochain enregistrement de la modification les réécrit de toute façon.
            db.execute("DELETE FROM segment_stops WHERE stop_id = ?", [stop_id])?;
            db.execute("DELETE FROM provisional_stops WHERE stop_uid = ?", [uid])?;
            Ok(Some(designating.len()))
        })
    }
}

/// Fait sauter la réécriture de l'alerte si son texte reçu n'est plus celui sur lequel elle a été faite.
fn check_rewritten_text(
    db: &Connection,
    alert: &AnalyzedAlert,
    previous: &AnalyzedAlert,
    settings: &mut AlertSettings,
) -> Result<()> {
    if settings.overrides.header_text.is_none() && settings.overrides.description_text.is_none() {
        return Ok(());
    }

    let received = readable(alert);
    // Sans base retenue, c'est le dernier texte relevé qui en tient lieu.
    let basis = settings.text_basis.clone().unwrap_or_else(|| readable(previous));
    let alert_number = &alert.alert_number;
    if !same_alert_text(&basis, &received) {
        db.execute(
            "UPDATE alert_first_seen SET header_override = NULL, description_override = NULL, text_basis = NULL
             WHERE alert_number = ?",
            [alert_number],
        )?;
        settings.overrides.header_text = None;
        settings.overrides.description_text = None;
        settings.text_basis = None;
        println!(
            "➔ Alert {alert_number}: source text changed, rewritten text dropped — {}",
            alert_text_change(&basis, &received)
        );
    } else if settings.text_basis.is_none() {
        db.execute(
            "UPDATE alert_first_seen SET text_basis = ? WHERE alert_number = ?",
            (serde_json::to_string(&basis)?, alert_number),
        )?;
        settings.text_basis = Some(basis);
    }
    Ok(())
}

/// Fait sauter les périodes saisies si le texte reçu annonce désormais une fin.
fn check_entered_periods(
    db: &mut Connection,
    alert: &AnalyzedAlert,
    previous: &AnalyzedAlert,
    settings: &mut AlertSettings,
) -> Result<()> {
    if settings.periods.is_none() {
        return Ok(());
    }

    // Sans base retenue, c'est le dernier relevé qui en tient lieu.
    let basis = settings.periods_basis.clone().unwrap_or_else(|| periods_basis(previous));
    let current = periods_basis(alert);
    let alert_number = &alert.alert_number;
    let set_basis = |db: &Connection, basis: &PeriodsBasis| -> Result<()> {
        let sql = "UPDATE alert_first_seen SET periods_basis = ? WHERE alert_number = ?";
        db.execute(sql, (serde_json::to_string(basis)?, alert_number))?;
        Ok(())
    };

    if same_alert_text(&basis.text, &current.text) {
        if settings.periods_basis.is_none() {
            set_basis(db, &basis)?;
            settings.periods_basis = Some(basis);
        }
    } else if end_announced(&basis.periods, &current.periods) {
        let transaction = db.transaction()?;
        transaction.execute(
            "UPDATE alert_first_seen SET periods_overridden = 0, periods_basis = NULL WHERE alert_number = ?",
            [alert_number],
        )?;
        transaction.execute("DELETE FROM alert_periods WHERE alert_number = ?", [alert_number])?;
        transaction.commit()?;
        settings.periods = None;
        settings.periods_basis = None;
        println!(
            "➔ Alert {alert_number}: source text changed, entered periods dropped — {}",
            alert_text_change(&basis.text, &current.text)
        );
    } else {
        // Aucune fin annoncée : la saisie reste, et c'est à cette lecture-ci que se jaugera la suivante.
        set_basis(db, &current)?;
        settings.periods_basis = Some(current);
    }
    Ok(())
}

/// Réhorodate des modifications.
fn touch(db: &Transaction, uids: impl IntoIterator<Item = i64>, now_seconds: i64) -> Result<()> {
    let mut statement = db.prepare_cached("UPDATE modifications SET updated_at = ? WHERE uid = ?")?;
    for uid in uids {
        statement.execute([now_seconds, uid])?;
    }
    Ok(())
}

/// Réécrit tout ce que porte une modification, ses propres colonnes exceptées.
fn write_modification(db: &Transaction, uid: i64, input: &ModificationInput) -> Result<()> {
    db.execute("DELETE FROM modification_patterns WHERE uid = ?", [uid])?;
    let mut insert =
        db.prepare_cached("INSERT OR IGNORE INTO modification_patterns (uid, pattern_id) VALUES (?, ?)")?;
    for pattern_id in &input.pattern_ids {
        insert.execute((uid, pattern_id))?;
    }

    db.execute("DELETE FROM modification_removed_stops WHERE uid = ?", [uid])?;
    let mut insert =
        db.prepare_cached("INSERT OR IGNORE INTO modification_removed_stops (uid, stop_id) VALUES (?, ?)")?;
    for stop_id in &input.removed_stop_ids {
        insert.execute((uid, stop_id))?;
    }

    write_segments(db, uid, &input.segments)?;

    // Les ensembles se réécrivent en entier, départs compris par cascade : rien au dehors ne les désigne.
    db.execute("DELETE FROM modification_trip_sets WHERE uid = ?", [uid])?;
    for (position, set) in input.trip_sets.iter().enumerate() {
        let (kind, from, to) = selection_columns(&set.selection);
        db.execute(
            "INSERT INTO modification_trip_sets (uid, position, enabled, kind, from_time, to_time)
             VALUES (?, ?, ?, ?, ?, ?)",
            (uid, position, set.enabled, kind, from, to),
        )?;
        write_departures(db, "modification_set_departures", &set.selection)?;
    }
    Ok(())
}

/// Remplace les tronçons en entier plutôt que de les rapprocher un à un — la liste est courte, et
/// l'interface renvoie de toute façon son état complet. Effacer les segments emporte leurs arrêts
/// et leurs points, par cascade.
fn write_segments(db: &Transaction, uid: i64, segments: &[DetourSegment]) -> Result<()> {
    db.execute("DELETE FROM segments WHERE uid = ?", [uid])?;
    let mut insert_segment = db.prepare_cached(
        "INSERT INTO segments (uid, segment, start_stop_id, end_stop_id, propagated_delay, terminus) VALUES (?, ?, ?, ?, ?, ?)",
    )?;
    let mut insert_stop = db.prepare_cached(
        "INSERT INTO segment_stops (uid, segment, position, stop_id, travel_time) VALUES (?, ?, ?, ?, ?)",
    )?;
    let mut insert_point = db.prepare_cached(
        "INSERT INTO segment_path (uid, segment, position, latitude, longitude) VALUES (?, ?, ?, ?, ?)",
    )?;
    let mut insert_waypoint = db.prepare_cached(
        "INSERT INTO segment_waypoints (uid, segment, position, latitude, longitude, mode) VALUES (?, ?, ?, ?, ?, ?)",
    )?;

    for (rank, segment) in segments.iter().enumerate() {
        let terminus = segment.terminus.map(|terminus| match terminus {
            DetourTerminus::Start => "start",
            DetourTerminus::End => "end",
        });
        let DetourSegment { start_stop_id, end_stop_id, propagated_delay, .. } = segment;
        insert_segment.execute((uid, rank, start_stop_id, end_stop_id, propagated_delay, terminus))?;
        for (position, stop) in segment.stops.iter().enumerate() {
            insert_stop.execute((uid, rank, position, &stop.stop_id, stop.travel_time))?;
        }
        for (position, point) in segment.path.iter().enumerate() {
            insert_point.execute((uid, rank, position, point.latitude, point.longitude))?;
        }
        for (position, DetourWaypoint { latitude, longitude, mode }) in segment.waypoints.iter().enumerate() {
            let mode = match mode {
                DetourLegMode::Route => "route",
                DetourLegMode::Free => "free",
            };
            insert_waypoint.execute((uid, rank, position, latitude, longitude, mode))?;
        }
    }
    Ok(())
}

/// Écrit ce qui se règle d'une info trafic déjà rangée — à appeler dans une transaction (cf.
/// [`DetourStore::save_alert`], [`DetourStore::create_custom_alert`]).
fn write_alert(
    db: &Transaction,
    contents: &Contents,
    alert_number: &str,
    input: &AlertSettingsInput,
    now_seconds: i64,
) -> Result<()> {
    let known = input.modification_uids.iter().copied().filter(|uid| contents.modifications.contains_key(uid));
    let wanted: Set<i64> = known.collect();
    let current: Set<i64> = contents.associated_with(alert_number).collect();
    let added: Vec<i64> = wanted.difference(&current).copied().collect();
    let removed: Vec<i64> = current.difference(&wanted).copied().collect();
    let own_periods = |uid: &i64| input.modification_periods.get(uid);
    // Celles qui restent associées mais dont les périodes propres changent : elles ne valent plus
    // aux mêmes moments.
    let reperiodized: Vec<i64> = wanted
        .intersection(&current)
        .copied()
        .filter(|uid| contents.modifications[uid].alert_periods.get(alert_number) != own_periods(uid))
        .collect();

    // Le texte réécrit l'est sur le dernier texte relevé : c'est de lui qu'il ne doit pas s'écarter.
    let AlertOverrides { header_text, description_text, cause, effect, url, image_url, image_alternative_text } =
        &input.overrides;
    let source = contents.alert_snapshots.get(alert_number);
    let rewritten = header_text.is_some() || description_text.is_some();
    let text_basis = source.filter(|_| rewritten).map(|alert| serde_json::to_string(&readable(alert))).transpose()?;
    // Les périodes saisies le sont sur la dernière analyse relevée : c'est elle qu'elles affinent.
    let periods_basis = source
        .filter(|_| input.periods.is_some())
        .map(|alert| serde_json::to_string(&periods_basis(alert)))
        .transpose()?;
    let impact = input.impact.as_ref();

    db.execute(
        "UPDATE alert_first_seen
         SET header_override = ?, description_override = ?, cause_override = ?, effect_override = ?,
             url_override = ?, image_override = ?, image_alt_override = ?, text_basis = ?, periods_overridden = ?,
             periods_basis = ?, impact_override = ?, impact_basis = ?
         WHERE alert_number = ?",
        params![
            header_text,
            description_text,
            cause,
            effect,
            url,
            image_url,
            image_alternative_text,
            text_basis,
            input.periods.is_some(),
            periods_basis,
            impact.map(|impact| serde_json::to_string(&impact.entities)).transpose()?,
            impact.map(|impact| &impact.basis),
            alert_number
        ],
    )?;

    db.execute("DELETE FROM alert_periods WHERE alert_number = ?", [alert_number])?;
    for (position, period) in input.periods.iter().flatten().enumerate() {
        let [start_date, start_time, end_date, end_time, from, to] = period_columns(period);
        db.execute(
            "INSERT INTO alert_periods
                (alert_number, position, start_date, start_time, end_date, end_time, daily_from, daily_to)
             VALUES (?, ?, ?, ?, ?, ?, ?, ?)",
            (alert_number, position, start_date, start_time, end_date, end_time, from, to),
        )?;
    }

    db.execute("DELETE FROM alert_skip_stops WHERE alert_number = ?", [alert_number])?;
    for SkipOverride { route_id, direction_id, stop_id, removed } in &input.skip_stops {
        db.execute(
            "INSERT OR REPLACE INTO alert_skip_stops (alert_number, route_id, direction_id, stop_id, removed)
             VALUES (?, ?, ?, ?, ?)",
            (alert_number, route_id, direction_id, stop_id, removed),
        )?;
    }

    db.execute("DELETE FROM dismissed_scopes WHERE alert_number = ?", [alert_number])?;
    for (route_id, direction_id) in &input.ignored_scopes {
        db.execute(
            "INSERT OR IGNORE INTO dismissed_scopes (alert_number, route_id, direction_id, dismissed_at)
             VALUES (?, ?, ?, ?)",
            (alert_number, route_id, direction_id, now_seconds),
        )?;
    }

    // Les ensembles se réécrivent en entier, départs compris par cascade : rien au dehors ne les
    // désigne.
    db.execute("DELETE FROM alert_trip_sets WHERE alert_number = ?", [alert_number])?;
    for (position, set) in input.trip_sets.iter().enumerate() {
        let (kind, from, to) = selection_columns(&set.selection);
        db.execute(
            "INSERT INTO alert_trip_sets
                (alert_number, position, route_id, direction_id, enabled, kind, from_time, to_time)
             VALUES (?, ?, ?, ?, ?, ?, ?, ?)",
            (alert_number, position, &set.route_id, set.direction_id, set.enabled, kind, from, to),
        )?;
        write_departures(db, "alert_set_departures", &set.selection)?;
    }

    for uid in &added {
        db.execute("INSERT INTO modification_alerts (uid, alert_number) VALUES (?, ?)", (uid, alert_number))?;
    }
    // Leurs périodes propres suivent, par cascade.
    for uid in &removed {
        db.execute("DELETE FROM modification_alerts WHERE uid = ? AND alert_number = ?", (uid, alert_number))?;
    }

    // Les périodes propres se réécrivent en entier, comme celles de l'info trafic.
    db.execute("DELETE FROM modification_alert_periods WHERE alert_number = ?", [alert_number])?;
    for uid in &wanted {
        let periods = own_periods(uid);
        db.execute(
            "UPDATE modification_alerts SET periods_overridden = ? WHERE uid = ? AND alert_number = ?",
            (periods.is_some(), uid, alert_number),
        )?;
        for (position, period) in periods.into_iter().flatten().enumerate() {
            let [start_date, start_time, end_date, end_time, from, to] = period_columns(period);
            db.execute(
                "INSERT INTO modification_alert_periods
                    (uid, alert_number, position, start_date, start_time, end_date, end_time, daily_from, daily_to)
                 VALUES (?, ?, ?, ?, ?, ?, ?, ?, ?)",
                (uid, alert_number, position, start_date, start_time, end_date, end_time, from, to),
            )?;
        }
    }

    touch(db, added.into_iter().chain(removed).chain(reperiodized), now_seconds)?;

    if let Some(custom_id) = custom_alert_id(alert_number) {
        db.execute("UPDATE custom_alerts SET unpublish_at = ? WHERE custom_id = ?", (input.unpublish_at, custom_id))?;
    }
    Ok(())
}

/// Les départs de l'ensemble qui vient d'être inséré, s'il en désigne.
fn write_departures(db: &Transaction, table: &str, selection: &TripSelection) -> Result<()> {
    let set_id = db.last_insert_rowid();
    let TripSelection::Departures { departures } = selection else { return Ok(()) };
    let sql = format!("INSERT OR IGNORE INTO {table} (set_id, stop_id, departure) VALUES (?, ?, ?)");
    let mut insert = db.prepare_cached(&sql)?;
    for Departure { stop_id, departure } in departures {
        insert.execute((set_id, stop_id, departure))?;
    }
    Ok(())
}

fn selection_columns(selection: &TripSelection) -> (&'static str, Option<i64>, Option<i64>) {
    match selection {
        TripSelection::Range { from, to } => ("range", *from, *to),
        TripSelection::Departures { .. } => ("departures", None, None),
    }
}

impl Contents {
    fn read(db: &Connection) -> Result<Self> {
        let mut contents = Self::default();

        each(db, "SELECT * FROM provisional_stops ORDER BY stop_uid", |row| {
            let stop_id = provisional_stop_id(row.get("stop_uid")?);
            let wheelchair_boarding = row.get("wheelchair_boarding")?;
            let fields = ProvisionalStopFields {
                name: row.get("name")?,
                latitude: row.get("latitude")?,
                longitude: row.get("longitude")?,
                stop_code: row.get("stop_code")?,
                description: row.get("description")?,
                zone_id: row.get("zone_id")?,
                parent_station: row.get("parent_station")?,
                wheelchair_boarding: if matches!(wheelchair_boarding, 1 | 2) { wheelchair_boarding } else { 0 },
                platform_code: row.get("platform_code")?,
            };
            contents.provisional_stops.insert(stop_id.clone(), ProvisionalStop { stop_id, fields });
            Ok(())
        })?;

        each(db, "SELECT * FROM custom_alerts ORDER BY custom_id", |row| {
            let alert = CustomAlert {
                created_at: row.get("created_at")?,
                published_at: row.get("published_at")?,
                unpublish_at: row.get("unpublish_at")?,
            };
            contents.custom_alerts.insert(custom_alert_number(row.get("custom_id")?), alert);
            Ok(())
        })?;

        each(db, "SELECT alert_number, route_id, direction_id FROM dismissed_scopes", |row| {
            contents.ignored_scopes.insert((row.get(0)?, row.get(1)?, row.get(2)?));
            Ok(())
        })?;

        contents.read_alerts(db)?;
        contents.read_modifications(db)?;
        Ok(contents)
    }

    fn read_alerts(&mut self, db: &Connection) -> Result<()> {
        each(db, "SELECT * FROM alert_first_seen", |row| {
            let alert_number: String = row.get("alert_number")?;
            let text = |column: &str| row.get::<_, Option<String>>(column);
            self.alert_first_seen.insert(alert_number.clone(), row.get("first_seen_at")?);
            if let Some(header) = text("header_text")? {
                self.alert_headers.insert(alert_number.clone(), header);
            }
            if let Some(snapshot) = text("snapshot")? {
                self.alert_snapshots.insert(alert_number.clone(), Arc::new(decode_alert(&snapshot)?));
            }

            let impact_basis = text("impact_basis")?.unwrap_or_default();
            let checked_basis = text("checked_basis")?.unwrap_or_default();
            let settings = AlertSettings {
                hidden: row.get("hidden")?,
                periods: row.get::<_, bool>("periods_overridden")?.then(Vec::new),
                overrides: AlertOverrides {
                    header_text: text("header_override")?,
                    description_text: text("description_override")?,
                    cause: text("cause_override")?,
                    effect: text("effect_override")?,
                    url: text("url_override")?,
                    image_url: text("image_override")?,
                    image_alternative_text: text("image_alt_override")?,
                },
                text_basis: text("text_basis")?.map(|json| serde_json::from_str(&json)).transpose()?,
                periods_basis: text("periods_basis")?.map(|json| serde_json::from_str(&json)).transpose()?,
                impact: match text("impact_override")? {
                    Some(json) => Some(ImpactOverride { entities: serde_json::from_str(&json)?, basis: impact_basis }),
                    None => None,
                },
                checked: row.get::<_, Option<i64>>("checked_at")?.map(|at| AlertCheck { at, basis: checked_basis }),
            };
            self.settings.insert(alert_number, settings);
            Ok(())
        })?;

        each(db, "SELECT * FROM alert_periods ORDER BY alert_number, position", |row| {
            let settings = self.settings.get_mut(&row.get::<_, String>("alert_number")?);
            if let Some(periods) = settings.and_then(|settings| settings.periods.as_mut()) {
                periods.push(saved_period(row)?);
            }
            Ok(())
        })?;

        each(db, "SELECT * FROM alert_skip_stops ORDER BY alert_number, route_id, direction_id, stop_id", |row| {
            self.skip_stops.entry(row.get("alert_number")?).or_default().push(SkipOverride {
                route_id: row.get("route_id")?,
                direction_id: row.get("direction_id")?,
                stop_id: row.get("stop_id")?,
                removed: row.get("removed")?,
            });
            Ok(())
        })?;

        let mut departures = read_departures(db, "alert_set_departures")?;
        each(db, "SELECT * FROM alert_trip_sets ORDER BY alert_number, position", |row| {
            self.trip_sets.entry(row.get("alert_number")?).or_default().push(TripSet {
                set_id: row.get("set_id")?,
                route_id: row.get("route_id")?,
                direction_id: row.get("direction_id")?,
                enabled: row.get("enabled")?,
                selection: read_selection(row, &mut departures)?,
            });
            Ok(())
        })
    }

    fn read_modifications(&mut self, db: &Connection) -> Result<()> {
        let mut modifications: Map<i64, Modification> = Map::default();
        each(db, "SELECT * FROM modifications ORDER BY uid", |row| {
            let uid = row.get("uid")?;
            let modification = Modification {
                uid,
                route_id: row.get("route_id")?,
                direction_id: row.get("direction_id")?,
                description: row.get("description")?,
                pattern_ids: Vec::new(),
                removed_stop_ids: Vec::new(),
                manual: row.get("manual")?,
                alert_numbers: Vec::new(),
                alert_periods: Map::default(),
                label_ids: Vec::new(),
                priority: row.get("priority")?,
                created_at: row.get("created_at")?,
                updated_at: row.get("updated_at")?,
                segments: Vec::new(),
                trip_sets: Vec::new(),
            };
            modifications.insert(uid, modification);
            Ok(())
        })?;

        /// Verse chaque ligne d'une requête dans la modification qu'elle cite.
        fn fill(
            db: &Connection,
            modifications: &mut Map<i64, Modification>,
            sql: &str,
            mut pour: impl FnMut(&mut Modification, &Row) -> Result<()>,
        ) -> Result<()> {
            each(db, sql, |row| match modifications.get_mut(&row.get::<_, i64>("uid")?) {
                Some(modification) => pour(modification, row),
                None => Ok(()),
            })
        }

        fill(
            db,
            &mut modifications,
            "SELECT * FROM modification_alerts ORDER BY uid, alert_number",
            |modification, row| {
                let alert_number: String = row.get("alert_number")?;
                if row.get("periods_overridden")? {
                    modification.alert_periods.insert(alert_number.clone(), Vec::new());
                }
                modification.alert_numbers.push(alert_number);
                Ok(())
            },
        )?;
        fill(
            db,
            &mut modifications,
            "SELECT * FROM modification_alert_periods ORDER BY uid, alert_number, position",
            |modification, row| {
                if let Some(periods) = modification.alert_periods.get_mut(&row.get::<_, String>("alert_number")?) {
                    periods.push(saved_period(row)?);
                }
                Ok(())
            },
        )?;

        // Dans l'ordre des noms, accents compris — ce que SQLite ne sait pas faire seul.
        let mut labels = Vec::new();
        each(db, "SELECT * FROM labels", |row| {
            labels.push(Label { label_id: row.get("label_id")?, name: row.get("name")?, color: row.get("color")? });
            Ok(())
        })?;
        labels.sort_by(|a, b| by_letters(&a.name, &b.name));
        self.labels = labels.into_iter().map(|label| (label.label_id, label)).collect();
        fill(db, &mut modifications, "SELECT * FROM modification_labels", |modification, row| {
            modification.label_ids.push(row.get("label_id")?);
            Ok(())
        })?;
        for modification in modifications.values_mut() {
            modification.label_ids.sort_by_key(|label_id| self.labels.get_index_of(label_id));
        }

        fill(
            db,
            &mut modifications,
            "SELECT * FROM modification_patterns ORDER BY uid, pattern_id",
            |modification, row| {
                modification.pattern_ids.push(row.get("pattern_id")?);
                Ok(())
            },
        )?;
        fill(
            db,
            &mut modifications,
            "SELECT * FROM modification_removed_stops ORDER BY uid, stop_id",
            |modification, row| {
                modification.removed_stop_ids.push(row.get("stop_id")?);
                Ok(())
            },
        )?;

        // Les segments d'abord, arrêts et points ensuite : les uns se rangent dans les autres par leur
        // rang, que l'écriture garde contigu depuis zéro.
        fill(db, &mut modifications, "SELECT * FROM segments ORDER BY uid, segment", |modification, row| {
            let terminus: Option<String> = row.get("terminus")?;
            modification.segments.push(DetourSegment {
                start_stop_id: row.get("start_stop_id")?,
                end_stop_id: row.get("end_stop_id")?,
                propagated_delay: row.get("propagated_delay")?,
                terminus: match terminus.as_deref() {
                    Some("start") => Some(DetourTerminus::Start),
                    Some("end") => Some(DetourTerminus::End),
                    _ => None,
                },
                ..Default::default()
            });
            Ok(())
        })?;
        fill(
            db,
            &mut modifications,
            "SELECT * FROM segment_stops ORDER BY uid, segment, position",
            |modification, row| {
                if let Some(segment) = modification.segments.get_mut(row.get::<_, usize>("segment")?) {
                    segment
                        .stops
                        .push(DetourStop { stop_id: row.get("stop_id")?, travel_time: row.get("travel_time")? });
                }
                Ok(())
            },
        )?;
        fill(
            db,
            &mut modifications,
            "SELECT * FROM segment_path ORDER BY uid, segment, position",
            |modification, row| {
                if let Some(segment) = modification.segments.get_mut(row.get::<_, usize>("segment")?) {
                    segment.path.push(Coordinates { latitude: row.get("latitude")?, longitude: row.get("longitude")? });
                }
                Ok(())
            },
        )?;
        fill(
            db,
            &mut modifications,
            "SELECT * FROM segment_waypoints ORDER BY uid, segment, position",
            |modification, row| {
                if let Some(segment) = modification.segments.get_mut(row.get::<_, usize>("segment")?) {
                    let mode: String = row.get("mode")?;
                    segment.waypoints.push(DetourWaypoint {
                        latitude: row.get("latitude")?,
                        longitude: row.get("longitude")?,
                        mode: if mode == "route" { DetourLegMode::Route } else { DetourLegMode::Free },
                    });
                }
                Ok(())
            },
        )?;

        let mut departures = read_departures(db, "modification_set_departures")?;
        fill(
            db,
            &mut modifications,
            "SELECT * FROM modification_trip_sets ORDER BY uid, position",
            |modification, row| {
                modification.trip_sets.push(ModificationTripSet {
                    set_id: row.get("set_id")?,
                    enabled: row.get("enabled")?,
                    selection: read_selection(row, &mut departures)?,
                });
                Ok(())
            },
        )?;

        self.modifications =
            modifications.into_iter().map(|(uid, modification)| (uid, Arc::new(modification))).collect();
        Ok(())
    }
}

/// Parcourt les lignes d'une requête.
fn each(db: &Connection, sql: &str, mut visit: impl FnMut(&Row) -> Result<()>) -> Result<()> {
    let mut statement = db.prepare_cached(sql)?;
    let mut rows = statement.query([])?;
    while let Some(row) = rows.next()? {
        visit(row)?;
    }
    Ok(())
}

/// Les départs désignés un à un, par ensemble de courses.
fn read_departures(db: &Connection, table: &str) -> Result<FxHashMap<i64, Vec<Departure>>> {
    let mut departures: FxHashMap<i64, Vec<Departure>> = FxHashMap::default();
    each(db, &format!("SELECT * FROM {table} ORDER BY set_id, departure, stop_id"), |row| {
        let departure = Departure { stop_id: row.get("stop_id")?, departure: row.get("departure")? };
        departures.entry(row.get("set_id")?).or_default().push(departure);
        Ok(())
    })?;
    Ok(departures)
}

/// La sélection d'un ensemble de courses.
fn read_selection(row: &Row, departures: &mut FxHashMap<i64, Vec<Departure>>) -> Result<TripSelection> {
    let kind: String = row.get("kind")?;
    Ok(if kind == "range" {
        TripSelection::Range { from: row.get("from_time")?, to: row.get("to_time")? }
    } else {
        TripSelection::Departures { departures: departures.remove(&row.get("set_id")?).unwrap_or_default() }
    })
}

fn readable(alert: &AnalyzedAlert) -> AlertText {
    readable_alert_text(&alert.header_text, &alert.description_text)
}

/// Ce qu'une analyse lit d'une info trafic, base de périodes qu'on y saisirait (cf. [`PeriodsBasis`]).
pub(super) fn periods_basis(alert: &AnalyzedAlert) -> PeriodsBasis {
    PeriodsBasis { text: readable(alert), periods: alert.periods.clone() }
}

/// D'une lecture de périodes à l'autre, une fin s'annonce-t-elle ? L'analyse en lit une là où elle n'en
/// lisait pas, ou une plus tôt. Un début déplacé, une fin repoussée n'en sont pas.
fn end_announced(before: &[AlertPeriod], after: &[AlertPeriod]) -> bool {
    let Some(end) = last_period_end(after) else { return false };
    last_period_end(before).is_none_or(|previous| end < previous)
}

/// Le relevé d'une info trafic, tel que la base le range en JSON.
pub(super) fn decode_alert(snapshot: &str) -> Result<AnalyzedAlert> {
    Ok(serde_json::from_str(snapshot)?)
}

/// « 2026-09-24T08:30 » donne « 2026-09-24 » et « 08:30 » ; sans heure, la date seule.
fn split_bound(bound: Option<&String>) -> (Option<&str>, Option<&str>) {
    match bound.map(|bound| bound.split_once('T').ok_or(bound)) {
        Some(Ok((date, time))) => (Some(date), Some(time)),
        Some(Err(date)) => (Some(date), None),
        None => (None, None),
    }
}

/// Les six colonnes d'une période saisie, dans l'ordre de la table.
fn period_columns(period: &SavedPeriod) -> [Option<&str>; 6] {
    let (start_date, start_time) = split_bound(period.start.as_ref());
    let (end_date, end_time) = split_bound(period.end.as_ref());
    let window = period.daily_window.as_ref();
    [
        start_date,
        start_time,
        end_date,
        end_time,
        window.map(|window| window.from.as_str()),
        window.map(|window| window.to.as_str()),
    ]
}

/// Une période telle que la base la range, relue.
fn saved_period(row: &Row) -> Result<SavedPeriod> {
    let bound = |date: &str, time: &str| -> Result<Option<String>> {
        let (date, time): (Option<String>, Option<String>) = (row.get(date)?, row.get(time)?);
        Ok(date.map(|date| time.map_or_else(|| date.clone(), |time| format!("{date}T{time}"))))
    };
    let window: (Option<String>, Option<String>) = (row.get("daily_from")?, row.get("daily_to")?);
    Ok(SavedPeriod {
        start: bound("start_date", "start_time")?,
        end: bound("end_date", "end_time")?,
        daily_window: window.0.zip(window.1).map(|(from, to)| DailyWindow { from, to }),
    })
}

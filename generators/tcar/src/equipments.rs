use gtfsrt_common::gtfs_rt::Alert;
use gtfsrt_disruptions::gtfs_rt::alert_text::join_translations;
use gtfsrt_disruptions::gtfs_rt::service_alerts::ServiceAlerts;
use gtfsrt_disruptions::gtfs_rt::stop_names::normalize_stop_name;
use gtfsrt_disruptions::utils::time::local;
use serde::Serialize;

use self::EquipmentType::{Elevator, Escalator};
use self::Platforms::{Both, ToBoulingrin, ToBraque};

const FEED_STALENESS: i64 = 10 * 60;

#[derive(Clone, Copy, Debug, PartialEq, Serialize)]
#[serde(rename_all = "SCREAMING_SNAKE_CASE")]
pub enum EquipmentType {
    Elevator,
    Escalator,
}

#[derive(Clone, Copy, Debug, PartialEq, Serialize)]
#[serde(rename_all = "SCREAMING_SNAKE_CASE")]
pub enum EquipmentStatus {
    InService,
    OutOfService,
    Unknown,
}

#[derive(Clone, Copy, Debug, PartialEq, Serialize)]
#[serde(rename_all = "SCREAMING_SNAKE_CASE")]
pub enum OutageCause {
    Failure,
}

struct Station {
    id: &'static str,
    name: &'static str,
    name_in_titles: &'static str,
    platform_to_braque: &'static str,
    platform_to_boulingrin: &'static str,
    elevator_fallback: &'static str,
}

#[derive(Clone, Copy)]
enum Platforms {
    Both,
    ToBraque,
    ToBoulingrin,
}

struct KnownEquipment {
    code: &'static str,
    former_code: Option<&'static str>,
    kind: EquipmentType,
    station: &'static Station,
    platforms: Platforms,
    name: &'static str,
}

const fn known(
    code: &'static str,
    kind: EquipmentType,
    station: &'static Station,
    platforms: Platforms,
    name: &'static str,
) -> KnownEquipment {
    KnownEquipment { code, former_code: None, kind, station, platforms, name }
}

const fn renamed(former_code: &'static str, equipment: KnownEquipment) -> KnownEquipment {
    KnownEquipment { former_code: Some(former_code), ..equipment }
}

const BEAUVOISINE: Station = Station {
    id: "TCAR:ST:BEAUV",
    name: "Beauvoisine",
    name_in_titles: "beauvoisine",
    platform_to_braque: "TCAR:BEAUV0",
    platform_to_boulingrin: "TCAR:BEAUV1",
    elevator_fallback: "Nous vous invitons à emprunter le métro aux stations Boulingrin ou Gare-Rue Verte.",
};
const GARE_RUE_VERTE: Station = Station {
    id: "TCAR:ST:GAREV",
    name: "Gare-Rue Verte",
    name_in_titles: "gare rue verte",
    platform_to_braque: "TCAR:GAREV0",
    platform_to_boulingrin: "TCAR:GAREV1",
    elevator_fallback: "Nous vous invitons à emprunter le métro aux stations Palais de Justice - Gisèle Halimi ou Beauvoisine.",
};
const PALAIS_DE_JUSTICE: Station = Station {
    id: "TCAR:ST:JUSTI",
    name: "Palais de Justice - Gisèle Halimi",
    name_in_titles: "palais de justice",
    platform_to_braque: "TCAR:JUSTI0",
    platform_to_boulingrin: "TCAR:JUSTI1",
    elevator_fallback: "Nous vous invitons à emprunter le métro aux stations Théâtre des Arts ou Gare-Rue Verte.",
};
const THEATRE_DES_ARTS: Station = Station {
    id: "TCAR:ST:TARTS",
    name: "Théâtre des Arts",
    name_in_titles: "theatre des arts",
    platform_to_braque: "TCAR:TARTS0",
    platform_to_boulingrin: "TCAR:TARTS1",
    elevator_fallback: "Nous vous invitons à emprunter le métro aux stations Joffre-Mutualité ou Palais de Justice - Gisèle Halimi.",
};
const JOFFRE_MUTUALITE: Station = Station {
    id: "TCAR:ST:JOFFR",
    name: "Joffre-Mutualité",
    name_in_titles: "joffre mutualite",
    platform_to_braque: "TCAR:JOFFR0",
    platform_to_boulingrin: "TCAR:JOFFR1",
    elevator_fallback: "Nous vous invitons à emprunter le métro aux stations Saint-Sever ou Théâtre des Arts.",
};

const EQUIPMENTS: &[KnownEquipment] = &[
    known("EU365", Elevator, &BEAUVOISINE, Both, "Extérieur"),
    known("EK653", Elevator, &BEAUVOISINE, ToBoulingrin, "Quai direction Boulingrin"),
    known("EK654", Elevator, &BEAUVOISINE, ToBraque, "Quai direction Georges Braque / Technopôle"),
    renamed("EK649", known("1CMQ8", Elevator, &GARE_RUE_VERTE, Both, "Extérieur")),
    known("EK647", Elevator, &GARE_RUE_VERTE, ToBoulingrin, "Quai direction Boulingrin"),
    renamed("EK648", known("1CMQ7", Elevator, &GARE_RUE_VERTE, ToBraque, "Quai direction Georges Braque / Technopôle")),
    known("EK643", Escalator, &GARE_RUE_VERTE, ToBoulingrin, "Montée depuis le quai direction Boulingrin"),
    known("EK644", Escalator, &GARE_RUE_VERTE, ToBraque, "Montée depuis le quai direction Georges Braque / Technopôle"),
    known("EK645", Escalator, &GARE_RUE_VERTE, ToBoulingrin, "Descente vers le quai direction Boulingrin"),
    known("EK646", Escalator, &GARE_RUE_VERTE, ToBraque, "Descente vers le quai direction Georges Braque / Technopôle"),
    known("ER036", Escalator, &GARE_RUE_VERTE, Both, "Montée vers le hall de la gare"),
    known("HT136", Elevator, &PALAIS_DE_JUSTICE, Both, "Extérieur"),
    known("HT135", Elevator, &PALAIS_DE_JUSTICE, ToBoulingrin, "Quai direction Boulingrin"),
    known("HT134", Elevator, &PALAIS_DE_JUSTICE, ToBraque, "Quai direction Georges Braque / Technopôle"),
    known("FC242", Escalator, &PALAIS_DE_JUSTICE, Both, "Montée depuis la mezzanine"),
    known("FC243", Escalator, &PALAIS_DE_JUSTICE, Both, "Descente vers la mezzanine"),
    known(
        "FC244",
        Escalator,
        &PALAIS_DE_JUSTICE,
        ToBraque,
        "Montée depuis le quai direction Georges Braque / Technopôle",
    ),
    known("FC245", Escalator, &PALAIS_DE_JUSTICE, ToBoulingrin, "Montée depuis le quai direction Boulingrin"),
    known("RW643", Escalator, &PALAIS_DE_JUSTICE, Both, "Montée vers la place Foch"),
    renamed("EK651", known("1CMR4", Elevator, &THEATRE_DES_ARTS, ToBoulingrin, "Quai direction Boulingrin")),
    renamed(
        "EK652",
        known("1CMR3", Elevator, &THEATRE_DES_ARTS, ToBraque, "Quai direction Georges Braque / Technopôle"),
    ),
    renamed("FB791", known("1CMR5", Elevator, &JOFFRE_MUTUALITE, ToBoulingrin, "Quai direction Boulingrin")),
    renamed(
        "FB792",
        known("1CMR6", Elevator, &JOFFRE_MUTUALITE, ToBraque, "Quai direction Georges Braque / Technopôle"),
    ),
];

#[derive(Debug, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct Equipment {
    id: &'static str,
    r#type: EquipmentType,
    stop_id: &'static str,
    stop_name: &'static str,
    platform_ids: Vec<&'static str>,
    name: &'static str,
    status: EquipmentStatus,
    #[serde(skip_serializing_if = "Option::is_none")]
    cause: Option<OutageCause>,
    #[serde(skip_serializing_if = "Option::is_none")]
    description: Option<String>,
}

#[derive(Debug, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct EquipmentStatuses {
    updated_at: Option<String>,
    equipments: Vec<Equipment>,
}

#[derive(Clone, Copy, PartialEq)]
enum Report {
    Restored,
    Notice,
    Outage,
}

impl Report {
    fn of(words: &[&str]) -> Self {
        if words.contains(&"ok") {
            Self::Restored
        } else if words.contains(&"bouton") {
            Self::Notice
        } else {
            Self::Outage
        }
    }
}

pub fn equipment_statuses(alerts: &ServiceAlerts, now: i64) -> EquipmentStatuses {
    let updated_at = alerts.header_timestamp();
    let entities = alerts.entities();
    let is_fresh = !entities.is_empty() && updated_at.is_some_and(|updated_at| now - updated_at <= FEED_STALENESS);
    EquipmentStatuses {
        updated_at: updated_at.map(|updated_at| local(updated_at).timestamp().to_string()),
        equipments: if is_fresh {
            reported_equipments(entities.iter().map(|entity| &entity.alert), now)
        } else {
            EQUIPMENTS.iter().map(|known| equipment(known, EquipmentStatus::Unknown, None)).collect()
        },
    }
}

fn reported_equipments<'a>(alerts: impl Iterator<Item = &'a Alert>, now: i64) -> Vec<Equipment> {
    let alerts: Vec<(&Alert, String)> =
        alerts.filter(|alert| is_active(alert, now)).map(|alert| (alert, normalized_title(alert))).collect();

    let statuses = EQUIPMENTS.iter().map(|known| {
        let reports: Vec<(Report, &Alert)> = alerts
            .iter()
            .filter_map(|(alert, title)| {
                let words: Vec<&str> = title.split(' ').collect();
                let concerned = mentions(&words, known) || (!has_known_code(&words) && describes(title, known));
                concerned.then(|| (Report::of(&words), *alert))
            })
            .collect();
        let find = |wanted| reports.iter().find(|(report, _)| *report == wanted).map(|(_, alert)| description(alert));
        match find(Report::Outage) {
            Some(description) => {
                let fallback = (known.kind == Elevator).then(|| known.station.elevator_fallback.to_owned());
                equipment(known, EquipmentStatus::OutOfService, fallback.or(description))
            }
            None => equipment(known, EquipmentStatus::InService, find(Report::Notice).flatten()),
        }
    });
    statuses.collect()
}

pub fn unlisted_equipment_titles(alerts: &ServiceAlerts) -> Vec<String> {
    let titles = alerts.entities().iter().filter(|entity| is_unlisted(&entity.alert));
    titles.map(|entity| join_translations(&entity.alert.header_text)).collect()
}

fn is_unlisted(alert: &Alert) -> bool {
    let title = normalized_title(alert);
    let words: Vec<&str> = title.split(' ').collect();
    words.iter().any(|word| word.starts_with("ascenseur") || word.starts_with("escalator")) && !has_known_code(&words)
}

fn equipment(known: &KnownEquipment, status: EquipmentStatus, description: Option<String>) -> Equipment {
    Equipment {
        id: known.code,
        r#type: known.kind,
        stop_id: known.station.id,
        stop_name: known.station.name,
        platform_ids: match known.platforms {
            Both => vec![known.station.platform_to_braque, known.station.platform_to_boulingrin],
            ToBraque => vec![known.station.platform_to_braque],
            ToBoulingrin => vec![known.station.platform_to_boulingrin],
        },
        name: known.name,
        status,
        cause: (status == EquipmentStatus::OutOfService).then_some(OutageCause::Failure),
        description,
    }
}

fn normalized_title(alert: &Alert) -> String {
    normalize_stop_name(&join_translations(&alert.header_text)).to_string()
}

fn mentions(words: &[&str], known: &KnownEquipment) -> bool {
    let codes = [Some(known.code), known.former_code];
    codes.into_iter().flatten().any(|code| words.iter().any(|word| word.eq_ignore_ascii_case(code)))
}

fn has_known_code(words: &[&str]) -> bool {
    EQUIPMENTS.iter().any(|known| mentions(words, known))
}

fn describes(title: &str, known: &KnownEquipment) -> bool {
    let has = |text| title.contains(text);
    known.kind == Elevator
        && has("ascenseur")
        && has(known.station.name_in_titles)
        && match known.platforms {
            Both => has("exterieur") && !has(" vers "),
            ToBraque => has("vers braque") || has("vers georges braque") || has("vers technopole"),
            ToBoulingrin => has("vers boulingrin"),
        }
}

fn description(alert: &Alert) -> Option<String> {
    Some(join_translations(&alert.description_text)).filter(|text| !text.is_empty())
}

fn is_active(alert: &Alert, now: i64) -> bool {
    alert.communication_period.is_empty()
        || alert.communication_period.iter().any(|period| {
            period.start.is_none_or(|start| start as i64 <= now) && period.end.is_none_or(|end| now < end as i64)
        })
}

#[cfg(test)]
mod tests {
    use gtfsrt_common::gtfs_rt::{TimeRange, TranslatedString, Translation};
    use rustc_hash::FxHashSet;

    use super::*;

    const NOW: i64 = 1_798_888_000;

    fn text(text: &str) -> Option<TranslatedString> {
        let translation = Translation { text: Some(text.to_owned()), language: None };
        Some(TranslatedString { translation: vec![translation] })
    }

    fn alert(title: &str) -> Alert {
        Alert { header_text: text(title), description_text: text("Détail"), ..Default::default() }
    }

    fn status(alerts: &[Alert], code: &str) -> (EquipmentStatus, Option<String>) {
        let equipments = reported_equipments(alerts.iter(), NOW);
        let found = equipments.into_iter().find(|equipment| equipment.id == code).unwrap();
        (found.status, found.description)
    }

    #[test]
    fn codes_are_unique() {
        let codes: Vec<&str> =
            EQUIPMENTS.iter().flat_map(|known| [Some(known.code), known.former_code]).flatten().collect();
        assert_eq!(codes.iter().collect::<FxHashSet<_>>().len(), codes.len());
    }

    #[test]
    fn an_outage_is_read_from_the_code_in_the_title() {
        let alerts = [
            alert("INFO ASCENSEURS THEATRE DES ARTS VERS BRAQUE/TECHNOPOLE HS (1CMR3)"),
            alert("INFO ESCALATORS GARE RUE VERTE DESCENDANT VERS BOULINGRIN (EK645)"),
        ];
        assert_eq!(status(&alerts, "1CMR3").0, EquipmentStatus::OutOfService);
        assert_eq!(status(&alerts, "EK645").0, EquipmentStatus::OutOfService);
        assert_eq!(status(&alerts, "1CMR4"), (EquipmentStatus::InService, None));
    }

    fn outages(title: &str) -> Vec<&'static str> {
        let equipments = reported_equipments(std::iter::once(&alert(title)), NOW);
        let broken = equipments.iter().filter(|equipment| equipment.status == EquipmentStatus::OutOfService);
        broken.map(|equipment| equipment.id).collect()
    }

    #[test]
    fn former_codes_still_designate_their_elevator() {
        assert_eq!(outages("INFO ASCENSEURS JOFFRE-MUTUALITE VERS BOULINGRIN HS (FB791)"), ["1CMR5"]);
        assert_eq!(outages("INFO ASCENSEURS GARE RUE VERTE EXTERIEUR HS (EK649)"), ["1CMQ8"]);
    }

    #[test]
    fn an_elevator_with_an_unknown_code_is_found_by_its_station_and_direction() {
        assert_eq!(outages("INFO ASCENSEURS PALAIS DE JUSTICE EXTERIEUR HS (1CMZ9)"), ["HT136"]);
        assert_eq!(outages("INFO ASCENSEURS BEAUVOISINE VERS BRAQUE/TECHNOPOLE HS (1CMZ9)"), ["EK654"]);
        assert_eq!(outages("INFO ASCENSEURS PALAIS DE JUSTICE VERS  BOULINGRIN HS"), ["HT135"]);
        assert!(outages("INFO ASCENSEURS PALAIS DE JUSTICE VERS BOULINGRIN OK (1CMZ9)").is_empty());
        assert!(outages("INFO ESCALATORS PALAIS DE JUSTICE MONTANT VERS BOULINGRIN (ZZ999)").is_empty());
        assert!(outages("Ascenseur indisponible et service de portage").is_empty());
    }

    #[test]
    fn a_known_code_wins_over_the_wording_of_the_title() {
        assert_eq!(outages("INFO ASCENSEURS BEAUVOISINE VERS BOULINGRIN HS (EK654)"), ["EK654"]);
    }

    #[test]
    fn the_wording_of_every_elevator_title_matches_its_code() {
        for (title, code) in [
            ("INFO ASCENSEURS BEAUVOISINE VERS BOULINGRIN HS", "EK653"),
            ("INFO ASCENSEURS GARE RUE VERTE EXTERIEUR HS", "1CMQ8"),
            ("INFO ASCENSEURS GARE RUE VERTE VERS BOULINGRIN HS", "EK647"),
            ("INFO ASCENSEURS GARE RUE VERTE VERS BRAQUE/TECHNOPOLE HS", "1CMQ7"),
            ("INFO ASCENSEURS PALAIS DE JUSTICE EXTERIEUR HS", "HT136"),
            ("INFO ASCENSEURS THEATRE DES ARTS VERS BOULINGRIN HS", "1CMR4"),
            ("INFO ASCENSEURS THEATRE DES ARTS VERS BRAQUE/TECHNOPOLE HS", "1CMR3"),
            ("INFO ASCENSEURS JOFFRE-MUTUALITE VERS BOULINGRIN HS", "1CMR5"),
            ("INFO ASCENSEURS JOFFRE-MUTUALITE VERS BRAQUE/TECHNOPOLE HS", "1CMR6"),
        ] {
            assert_eq!(outages(title), [code]);
        }
    }

    #[test]
    fn equipments_name_the_platforms_they_serve() {
        let equipments = reported_equipments(std::iter::empty(), NOW);
        let platforms = |code| &equipments.iter().find(|equipment| equipment.id == code).unwrap().platform_ids;
        assert_eq!(*platforms("EK646"), ["TCAR:GAREV0"]);
        assert_eq!(*platforms("FC245"), ["TCAR:JUSTI1"]);
        assert_eq!(*platforms("HT136"), ["TCAR:JUSTI0", "TCAR:JUSTI1"]);
    }

    #[test]
    fn only_outages_have_a_cause() {
        let alerts = [alert("INFO ASCENSEURS PALAIS DE JUSTICE EXTERIEUR HS (HT136)")];
        for equipment in reported_equipments(alerts.iter(), NOW) {
            assert_eq!(equipment.cause, (equipment.id == "HT136").then_some(OutageCause::Failure));
        }
    }

    #[test]
    fn a_broken_elevator_suggests_other_stations() {
        let alerts = [
            alert("INFO ASCENSEURS JOFFRE-MUTUALITE VERS BOULINGRIN HS (1CMR5)"),
            alert("INFO ESCALATORS GARE RUE VERTE DESCENDANT VERS BOULINGRIN (EK645)"),
        ];
        let equipments = reported_equipments(alerts.iter(), NOW);
        let broken = equipments.iter().find(|equipment| equipment.id == "1CMR5").unwrap();
        let expected = serde_json::json!({
            "id": "1CMR5",
            "type": "ELEVATOR",
            "stopId": "TCAR:ST:JOFFR",
            "stopName": "Joffre-Mutualité",
            "platformIds": ["TCAR:JOFFR1"],
            "name": "Quai direction Boulingrin",
            "status": "OUT_OF_SERVICE",
            "cause": "FAILURE",
            "description": "Nous vous invitons à emprunter le métro aux stations Saint-Sever ou Théâtre des Arts.",
        });
        assert_eq!(serde_json::to_value(broken).unwrap(), expected);
        assert_eq!(status(&alerts, "EK645").1, Some("Détail".to_owned()));
        assert_eq!(status(&alerts, "1CMR6").1, None);
    }

    #[test]
    fn a_restored_equipment_is_in_service_unless_an_outage_remains() {
        let restored = alert("INFO ASCENSEURS THEATRE DES ARTS VERS BOULINGRIN OK (1CMR4)");
        let outage = alert("INFO ASCENSEURS THEATRE DES ARTS VERS BOULINGRIN HS (1CMR4)");
        assert_eq!(status(std::slice::from_ref(&restored), "1CMR4"), (EquipmentStatus::InService, None));
        assert_eq!(status(&[restored, outage], "1CMR4").0, EquipmentStatus::OutOfService);
    }

    #[test]
    fn a_broken_call_button_leaves_the_elevator_in_service() {
        let alerts = [alert("INFO ASCENSEURS BEAUVOISINE EXTERIEUR Bouton d'appel extérieur HS (EU365)")];
        assert_eq!(status(&alerts, "EU365"), (EquipmentStatus::InService, Some("Détail".to_owned())));
    }

    #[test]
    fn alerts_outside_their_period_are_ignored() {
        let mut ended = alert("INFO ASCENSEURS PALAIS DE JUSTICE EXTERIEUR HS (HT136)");
        ended.communication_period = vec![TimeRange { start: None, end: Some(NOW as u64) }];
        assert_eq!(status(&[ended], "HT136").0, EquipmentStatus::InService);
    }

    #[test]
    fn statuses_are_unknown_without_a_recent_feed() {
        let statuses = equipment_statuses(&ServiceAlerts::new(&[]), NOW);
        assert!(statuses.updated_at.is_none());
        assert!(statuses.equipments.iter().all(|equipment| equipment.status == EquipmentStatus::Unknown));
    }

    #[test]
    fn equipments_missing_from_the_inventory_are_noticed() {
        assert!(is_unlisted(&alert("INFO ASCENSEURS PALAIS DE JUSTICE EXTERIEUR HS (1CMZ9)")));
        assert!(is_unlisted(&alert("Coupure d'électricité, les escalators sont actuellement indisponibles")));
        assert!(!is_unlisted(&alert("INFO ASCENSEURS JOFFRE-MUTUALITE VERS BOULINGRIN HS (1CMR5)")));
        assert!(!is_unlisted(&alert("INFO ASCENSEURS JOFFRE-MUTUALITE VERS BOULINGRIN HS (FB791)")));
        assert!(!is_unlisted(&alert("15 : arrêt Martainville déplacé")));
    }
}

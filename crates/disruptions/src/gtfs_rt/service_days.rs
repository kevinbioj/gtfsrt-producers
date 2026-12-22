//! Les journées de service, et la course qui y circule vraiment.

use jiff::civil::Date;
use rustc_hash::FxHashMap;

use super::static_gtfs::{SERVICE_ADDED, SERVICE_REMOVED, StaticGtfs, TripMeta};
use crate::config::SERVICE_RUN_MARGIN;
use crate::utils::collections::{Id, Set};
use crate::utils::time::{add_days, gtfs_date, local_date, midnight_of, today};

/// Une journée de service : sa date au format GTFS, son minuit, et les services qui y circulent.
#[derive(Clone, Debug)]
pub struct ServiceDay {
    pub date: Id,
    pub midnight: i64,
    pub services: Set<Id>,
}

/// Les journées de service voisines d'aujourd'hui, aux décalages demandés.
///
/// Bornes calculées par `midnight_of` et non par tranches de 86 400 s : les jours de changement d'heure
/// ne durent pas vingt-quatre heures, et toutes leurs courses seraient décalées d'une heure.
pub fn service_days(gtfs: &StaticGtfs, offsets: &[i64]) -> Vec<ServiceDay> {
    let today = today();
    offsets.iter().map(|offset| service_day(gtfs, add_days(today, *offset))).collect()
}

/// Les journées de service susceptibles de porter une course qui circule entre `from` et `to`
/// (secondes epoch) : de la veille de `from` — une course partie à « 25:10:00 » appartient à la
/// journée d'hier et roule ce matin — jusqu'à celle de `to`.
pub fn service_days_between(gtfs: &StaticGtfs, from: i64, to: i64) -> Vec<ServiceDay> {
    let last = local_date(to);
    let mut date = add_days(local_date(from), -1);
    let mut days = Vec::new();
    while date <= last {
        days.push(service_day(gtfs, date));
        date = add_days(date, 1);
    }
    days
}

/// La journée de service d'une date donnée.
pub fn service_day(gtfs: &StaticGtfs, date: Date) -> ServiceDay {
    let name = gtfs_date(date);
    let services = active_services(gtfs, date.weekday().to_monday_zero_offset() as usize, &name);
    ServiceDay { date: name.into(), midnight: midnight_of(date), services }
}

/// Une course rattachée à la journée de service où elle circule.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ServiceRun {
    pub trip_id: Id,
    pub date: Id,
}

/// De combien `reference` manque le créneau d'une course : 0 pendant qu'elle roule.
fn slot_distance(reference: i64, departure: i64, arrival: i64) -> i64 {
    0.max(departure - reference).max(reference - arrival)
}

/// L'exemplaire de la course qui circule vraiment, et la journée de service dont il relève.
/// `None` lorsqu'aucun n'est rattachable à l'une des journées candidates — course que le GTFS ne
/// décrit plus, horaire théorique en retard sur le service en cours, ou `reference` à plus de
/// `SERVICE_RUN_MARGIN` du créneau de la course.
///
/// Deux corrections en une, parce que c'est le même geste.
///
/// La première est la journée, que le flux ne nomme pas : sans elle, le consommateur doit la deviner,
/// et les journées de service se chevauchent — après minuit, celle d'hier est encore ouverte. Le GTFS
/// écrit l'horaire d'une course en secondes depuis le minuit de sa journée de service, jamais en
/// instants : posé sur deux journées différentes, le même horaire donne deux créneaux distants de
/// vingt-quatre heures. Il suffit donc de regarder lequel encadre `reference` — l'instant que le flux
/// annonce pour la course. Le retard d'un véhicule se compte en minutes, l'écart entre deux journées
/// candidates en heures : aucune confusion possible, y compris pour une course écrite « 25:10 » que le
/// GTFS range la veille du soir où elle roule.
///
/// Encore faut-il qu'un créneau encadre `reference` : le plus proche n'y suffit pas. Un véhicule garé
/// sur sa course du matin, que la source annonce encore le soir, se trouve alors plus près du départ
/// de demain que de l'arrivée d'aujourd'hui. Au-delà de `SERVICE_RUN_MARGIN`, aucune journée
/// n'est retenue.
///
/// La seconde est l'identifiant lui-même. Le GTFS décrit une même course une fois par service qui
/// l'assure, sous un `trip_id` par exemplaire, et le SAE se trompe d'exemplaire : il annonce le
/// vendredi la course du samedi, qui existe bel et bien mais ne circule pas ce jour-là. On met donc en
/// balance toutes les versions de la course (cf. `course_versions`), et non la seule annoncée ; sans
/// quoi celle du samedi, jugée valide demain, sortirait avec la journée de demain.
///
/// Une course que le GTFS a éclatée (cf. `split_trips`) n'a pour versions que celles qui la remplacent :
/// le SAE annonce la course d'origine, le GTFS dit lesquelles en tiennent lieu, chacune sur son service.
/// Le calendrier choisit celle du jour ; l'horaire, la journée — une part écrite « 24:35 » relève de la
/// veille, comme toute course.
///
/// Ne sont retenues que les journées où le service de la version examinée circule réellement : le
/// calendrier écarte à lui seul la plupart des ambiguïtés, l'horaire tranche le reste.
pub fn resolve_service_run(
    gtfs: &StaticGtfs,
    days: &[ServiceDay],
    trip_id: &str,
    reference: i64,
) -> Option<ServiceRun> {
    // Course absente de l'index : elle n'a pas d'horaire, donc pas de version connue. Elle reste seule
    // candidate — le calendrier tranchera, ou personne.
    let alone = [Id::from(trip_id)];
    let versions: &[Id] = gtfs
        .split_trips
        .get(trip_id)
        .or_else(|| gtfs.course_versions.get(gtfs.trip_course_keys.get(trip_id)?))
        .map_or(&alone, Vec::as_slice);

    let mut best: Option<(i64, ServiceRun)> = None;
    for candidate in versions {
        let (Some(meta), Some(departure), Some(arrival)) =
            (gtfs.trips.get(candidate), gtfs.trip_departures.get(candidate), gtfs.trip_arrivals.get(candidate))
        else {
            continue;
        };

        for ServiceDay { date, midnight, services } in days {
            if !services.contains(&meta.service_id) {
                continue;
            }

            // Distance de `reference` au créneau de la course ce jour-là : nulle pendant qu'elle roule, et
            // c'est de combien elle le manque sinon.
            let distance = slot_distance(reference, midnight + departure, midnight + arrival);
            if distance > SERVICE_RUN_MARGIN {
                continue;
            }

            // À égalité — deux versions qui circulent le même jour —, on garde celle que la source annonce :
            // un identifiant ne se réécrit que lorsqu'il le faut.
            if best
                .as_ref()
                .is_none_or(|(known, _)| distance < *known || (distance == *known && **candidate == *trip_id))
            {
                best = Some((distance, ServiceRun { trip_id: candidate.clone(), date: date.clone() }));
            }
        }
    }

    best.map(|(_, run)| run)
}

/// La course du jour la plus proche de celle qu'annonce l'ancien GTFS-RT, et la journée de service dont
/// elle relève. `None` lorsque la course annoncée est inconnue du GTFS, ou qu'aucune course
/// rattachable ne partage sa ligne, son sens, son origine et sa destination.
///
/// L'ancien GTFS-RT se trompe de grille, et pas seulement d'exemplaire : il fait rouler le dimanche le
/// 08:51 du samedi, quand le dimanche n'a qu'un 08:39 et un 09:04. La course annoncée n'a alors aucune
/// version qui circule (cf. `resolve_service_run`), et on ne retient plus d'elle que ce qui la situe sur
/// la ligne — sens, quai d'origine, quai de destination — et son horaire, pour choisir parmi les
/// courses qui circulent celle qui part au plus près.
///
/// L'horaire annoncé se pose sur la journée où la course annoncée encadrerait `reference`, qu'elle y
/// circule ou non : c'est de ce départ-là que la course retenue doit être la plus proche. Une course
/// annoncée qui circule bel et bien est à distance nulle d'elle-même, et reste donc retenue.
///
/// La course retenue doit encadrer `reference` à `SERVICE_RUN_MARGIN` près, comme dans
/// `resolve_service_run`.
pub fn resolve_nearest_run(
    gtfs: &StaticGtfs,
    days: &[ServiceDay],
    trip_id: &str,
    reference: i64,
) -> Option<ServiceRun> {
    let announced = gtfs.trips.get(trip_id)?;
    let stop_ids = gtfs.trip_stop_sequences.get(trip_id)?.stop_ids();
    let departure = gtfs.trip_departures.get(trip_id)?;
    let arrival = gtfs.trip_arrivals.get(trip_id)?;
    let termini = (stop_ids.first()?, stop_ids.last()?);

    // Le départ annoncé, posé sur la journée où la course encadrerait `reference`.
    let (_, announced_departure) = days
        .iter()
        .map(|day| {
            let distance = slot_distance(reference, day.midnight + departure, day.midnight + arrival);
            (distance, day.midnight + departure)
        })
        .min_by_key(|(distance, _)| *distance)?;

    let mut best: Option<(i64, ServiceRun)> = None;
    for ServiceDay { date, midnight, services } in days {
        for candidate in services.iter().flat_map(|service_id| line_trips(gtfs, service_id, announced)) {
            let stop_ids = gtfs.trip_stop_sequences.get(candidate).map_or(&[][..], |schedule| schedule.stop_ids());
            if stop_ids.first().zip(stop_ids.last()) != Some(termini) {
                continue;
            }
            let (Some(departure), Some(arrival)) =
                (gtfs.trip_departures.get(candidate), gtfs.trip_arrivals.get(candidate))
            else {
                continue;
            };
            if slot_distance(reference, midnight + departure, midnight + arrival) > SERVICE_RUN_MARGIN {
                continue;
            }

            // À égalité, on garde celle que la source annonce, comme `resolve_service_run`.
            let distance = (midnight + departure - announced_departure).abs();
            if best
                .as_ref()
                .is_none_or(|(known, _)| distance < *known || (distance == *known && **candidate == *trip_id))
            {
                best = Some((distance, ServiceRun { trip_id: candidate.clone(), date: date.clone() }));
            }
        }
    }

    best.map(|(_, run)| run)
}

/// Les courses d'un service sur la ligne et dans le sens de celle-ci. L'index se bâtit à la première demande.
fn line_trips<'a>(gtfs: &'a StaticGtfs, service_id: &Id, line: &TripMeta) -> &'a [Id] {
    let index = gtfs.derived.trips_by_line.get_or_init(|| {
        let mut index: FxHashMap<(Id, Id, i64), Vec<Id>> = FxHashMap::default();
        for (service_id, trip_ids) in &gtfs.service_trips {
            for trip_id in trip_ids {
                let Some(meta) = gtfs.trips.get(trip_id) else { continue };
                let key = (service_id.clone(), meta.route_id.clone(), meta.direction_id);
                index.entry(key).or_default().push(trip_id.clone());
            }
        }
        index
    });
    index.get(&(service_id.clone(), line.route_id.clone(), line.direction_id)).map_or(&[], Vec::as_slice)
}

/// La clé sous laquelle une course est dite servie par le flux source (cf. `covered`).
pub fn trip_run(trip_id: &str, date: &str) -> String {
    format!("{trip_id}:{date}")
}

/// La course et la journée de service d'une clé [`trip_run`] — l'identifiant de course porte lui-même
/// des « : ».
pub fn split_run(run: &str) -> (&str, &str) {
    run.rsplit_once(':').unwrap_or((run, ""))
}

/// Services actifs une journée donnée, `weekday` comptant à partir de 0 pour le lundi : le calendrier
/// hebdomadaire d'abord, que les exceptions datées viennent ensuite amender. Le GTFS du réseau ne
/// publie pas `calendar.txt` et énumère chaque journée de chaque service en ajout : tout y vient alors
/// des seules exceptions.
fn active_services(gtfs: &StaticGtfs, weekday: usize, date: &str) -> Set<Id> {
    let mut services = Set::default();

    for (service_id, calendar) in &gtfs.calendars {
        let started = calendar.start_date.is_empty() || date >= calendar.start_date.as_str();
        let ended = !calendar.end_date.is_empty() && date > calendar.end_date.as_str();
        if calendar.weekdays[weekday] && started && !ended {
            services.insert(service_id.clone());
        }
    }

    for (service_id, exceptions) in &gtfs.calendar_exceptions {
        match exceptions.get(date) {
            Some(&SERVICE_ADDED) => drop(services.insert(service_id.clone())),
            Some(&SERVICE_REMOVED) => drop(services.shift_remove(service_id)),
            _ => {}
        }
    }

    services
}

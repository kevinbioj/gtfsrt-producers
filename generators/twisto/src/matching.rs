//! Rapproche les courses qu'annonce le SAE de celles du GTFS.

use std::sync::Arc;

use crate::{
    gtfs::{Gtfs, Trip, TripStop, format_service_time},
    service_days::{ServiceDate, ServiceDay},
    siri::MonitoredJourney,
};

/// Comment la course a été rapprochée du GTFS, pour le journal.
#[derive(Clone, Copy, Debug, PartialEq)]
pub enum MatchedBy {
    TripId,
    OriginDeparture,
    Departure,
    None,
}

impl MatchedBy {
    pub fn label(self) -> &'static str {
        match self {
            Self::TripId => "trip-id",
            Self::OriginDeparture => "origin-departure",
            Self::Departure => "departure",
            Self::None => "none",
        }
    }
}

/// La course du GTFS qu'assure le véhicule, ou la course supplémentaire à déclarer à sa place.
pub struct TripMatch<'a> {
    /// La course du GTFS ; `None` pour une course supplémentaire.
    pub trip: Option<&'a Trip>,
    stops: Vec<TripStop>,
    pub trip_id: String,
    pub route_id: String,
    pub direction_id: u32,
    pub service_date: ServiceDate,
    /// Destination : celle du GTFS quand la course y figure, celle du SAE sinon.
    pub headsign: String,
    /// Heure de départ, pour une course supplémentaire seulement : elle situe une course qu'aucun horaire théorique ne
    /// décrit. Sur une course du GTFS, elle ne dirait rien de plus que son identifiant et sa journée de service, et un
    /// écart de quelques secondes avec l'horaire publié suffirait à la faire tenir pour fautive.
    pub start_time: Option<String>,
    pub by: MatchedBy,
    /// Plusieurs courses du GTFS convenaient également : celle retenue peut n'être pas la bonne.
    pub ambiguous: bool,
}

impl<'a> TripMatch<'a> {
    fn scheduled(
        trip: &'a Trip,
        service_date: ServiceDate,
        journey: &MonitoredJourney,
        by: MatchedBy,
        ambiguous: bool,
    ) -> Self {
        let headsign = if trip.headsign.is_empty() { &*journey.destination_name } else { &trip.headsign };
        Self {
            trip: Some(trip),
            stops: trip.stops(),
            trip_id: trip.id.to_string(),
            route_id: trip.route_id.to_string(),
            direction_id: trip.direction_id,
            service_date,
            headsign: headsign.to_owned(),
            start_time: None,
            by,
            ambiguous,
        }
    }

    /// Une course supplémentaire : le GTFS ne la décrit pas, on la déclare telle qu'elle est annoncée.
    fn extra(journey: &MonitoredJourney, route_id: Option<&Arc<str>>, reference: i64) -> Self {
        let service_date = ServiceDate::containing(reference);
        let line = if journey.line_ref.is_empty() { &journey.line_name } else { &journey.line_ref };

        // Le nom de course du SAE fait l'identifiant : c'est le seul dont il soit constant d'un relevé à l'autre. À
        // défaut, la référence datée de la course, qu'il donne toujours.
        let trip_id = [&journey.journey_name, &journey.dated_journey_ref].into_iter().find(|id| !id.is_empty());

        Self {
            trip: None,
            stops: Vec::new(),
            trip_id: trip_id.cloned().unwrap_or_else(|| format!("{line}-{}", journey.vehicle_id)),
            route_id: route_id.map_or_else(|| line.clone(), |id| id.to_string()),
            direction_id: journey.direction_id,
            start_time: Some(format_service_time(reference - service_date.midnight)),
            service_date,
            headsign: journey.destination_name.clone(),
            by: MatchedBy::None,
            ambiguous: false,
        }
    }

    /// L'horaire théorique de la course, vide lorsque rien ne le décrit.
    pub fn stops(&self) -> &[TripStop] {
        &self.stops
    }

    /// L'instant où l'horaire théorique fait arriver la course à son terminus. Le producteur s'en sert pour garder la
    /// course au feed jusqu'à cette heure passée, même terminée en avance.
    pub fn ends_at(&self) -> Option<i64> {
        Some(self.service_date.midnight + self.trip?.arrival()?)
    }

    /// L'identifiant de la course dans le feed. Il porte la journée de service : deux occurrences d'une même course
    /// peuvent circuler ensemble (celle d'hier qui s'achève après minuit et celle d'aujourd'hui).
    pub fn key(&self) -> String {
        format!("{}:{}", self.trip_id, self.service_date.date)
    }
}

/// Amplitude maximale d'une journée de service, en secondes : au-delà, l'horaire relève d'un autre jour.
const MAX_SERVICE_DAY_SPAN: i64 = 30 * 3600;

/// Rapproche la course qu'annonce le SAE de celle du GTFS, par trois chemins de fiabilité décroissante :
///
///  1. le **nom de course** du SAE est l'identifiant GTFS. C'est le cas du tramway ;
///  2. sinon, la ligne, l'**arrêt d'origine** et l'**heure de départ théorique** désignent la course. Les courses de bus
///     portent un nom que le GTFS ignore, mais ce triplet les identifie : sur une journée de semaine, il ne laisse
///     d'ambiguïté que sur une douzaine de courses scolaires en double ;
///  3. à défaut, la ligne et l'heure de départ seules : le SAE et le GTFS peuvent ne pas s'accorder sur le point de
///     départ d'une mission.
///
/// Aucun des trois n'aboutissant, la course est déclarée **supplémentaire** : c'est le cas des substitutions de tramway
/// (B1, B2, B3), dont la ligne même est absente du GTFS.
///
/// Les journées candidates sont parcourues dans l'ordre reçu, aujourd'hui d'abord.
pub fn match_trip<'a>(gtfs: &'a Gtfs, days: &[ServiceDay], journey: &MonitoredJourney) -> TripMatch<'a> {
    let reference = journey.origin_aimed_departure.unwrap_or(journey.recorded_at);

    if let Some(trip) = gtfs.trip(&journey.journey_name) {
        let date = resolve_service_date(days, trip, reference).unwrap_or_else(|| ServiceDate::containing(reference));
        return TripMatch::scheduled(trip, date, journey, MatchedBy::TripId, false);
    }

    // Le nom commercial est un libellé d'affichage que le GTFS ne connaît pas toujours : il ne sert que de recours.
    let route_id = gtfs.resolve_route_id(&journey.line_ref).or_else(|| gtfs.resolve_route_id(&journey.line_name));

    route_id
        .and_then(|route_id| match_by_departure(gtfs, days, journey, route_id, journey.origin_aimed_departure?))
        .unwrap_or_else(|| TripMatch::extra(journey, route_id, reference))
}

/// Cherche la course par son heure de départ. La première journée qui propose des candidates l'emporte : les journées
/// sont distantes de vingt-quatre heures, et une course annoncée ne peut relever que de l'une d'elles.
fn match_by_departure<'a>(
    gtfs: &'a Gtfs,
    days: &[ServiceDay],
    journey: &MonitoredJourney,
    route_id: &Arc<str>,
    aimed_departure: i64,
) -> Option<TripMatch<'a>> {
    let origin = gtfs.resolve_stop_id(&journey.origin_stop_ref);

    days.iter().find_map(|day| {
        let departure = aimed_departure - day.date.midnight;
        if !(0..=MAX_SERVICE_DAY_SPAN).contains(&departure) {
            return None;
        }

        let operating: Vec<_> =
            gtfs.trips_departing(route_id, departure).filter(|trip| trip.operates_on(day.day)).collect();
        let from_origin: Vec<_> = operating
            .iter()
            .copied()
            .filter(|trip| origin.is_some() && trip.first_stop().map(|stop| stop.stop_id).as_ref() == origin)
            .collect();

        let (by, candidates) = if from_origin.is_empty() {
            (MatchedBy::Departure, operating)
        } else {
            (MatchedBy::OriginDeparture, from_origin)
        };
        let candidates = narrow(gtfs, candidates, journey);
        let trip = candidates.first()?;
        Some(TripMatch::scheduled(trip, day.date.clone(), journey, by, candidates.len() > 1))
    })
}

/// Départage plusieurs courses au même départ, par critères de plus en plus fins : le sens, puis le terminus, puis les
/// arrêts que le SAE annonce, qui doivent tous figurer dans l'horaire théorique. Un critère qui n'en retient aucune est
/// ignoré, faute de pouvoir trancher.
///
/// Le réseau compte une douzaine de courses scolaires strictement jumelles, que rien ne distingue : la première est alors
/// retenue, et l'appelant en est averti (cf. [`TripMatch::ambiguous`]).
fn narrow<'a>(gtfs: &Gtfs, mut candidates: Vec<&'a Trip>, journey: &MonitoredJourney) -> Vec<&'a Trip> {
    if candidates.len() <= 1 {
        return candidates;
    }

    keep_if_any(&mut candidates, |trip| trip.direction_id == journey.direction_id);

    if let Some(destination) = gtfs.resolve_stop_id(&journey.destination_stop_ref) {
        keep_if_any(&mut candidates, |trip| trip.last_stop().is_some_and(|stop| stop.stop_id == *destination));
    }

    let announced: Vec<_> = journey.calls.iter().filter_map(|call| gtfs.resolve_stop_id(&call.stop_ref)).collect();
    if !announced.is_empty() {
        keep_if_any(&mut candidates, |trip| announced.iter().all(|stop_id| trip.serves(stop_id)));
    }

    candidates
}

fn keep_if_any(candidates: &mut Vec<&Trip>, predicate: impl Fn(&Trip) -> bool) {
    if candidates.iter().any(|trip| predicate(trip)) {
        candidates.retain(|trip| predicate(trip));
    }
}

/// La journée de service d'une course dont on connaît l'identifiant GTFS, ou `None` lorsqu'aucune journée candidate ne la
/// fait circuler. Posé sur deux journées différentes, le même horaire donne deux créneaux distants de vingt-quatre
/// heures : il suffit de regarder lequel encadre l'instant annoncé.
fn resolve_service_date(days: &[ServiceDay], trip: &Trip, reference: i64) -> Option<ServiceDate> {
    let (departure, arrival) = (trip.departure()?, trip.arrival()?);

    days.iter()
        .filter(|day| trip.operates_on(day.day))
        // Distance de la référence au créneau de la course ce jour-là : nulle pendant qu'elle roule. À égalité,
        // `min_by_key` garde la première.
        .min_by_key(|day| {
            let midnight = day.date.midnight;
            (midnight + departure - reference).max(reference - (midnight + arrival)).max(0)
        })
        .map(|day| day.date.clone())
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{
        config::CANDIDATE_DAY_OFFSETS,
        gtfs::tests::{MIDNIGHT, gtfs},
        service_days::service_days,
    };

    fn journey(departure: i64) -> MonitoredJourney {
        MonitoredJourney {
            vehicle_id: "Keolis_1".into(),
            line_ref: "5".into(),
            journey_name: "unknown".into(),
            origin_aimed_departure: Some(MIDNIGHT + departure),
            recorded_at: MIDNIGHT + departure,
            ..Default::default()
        }
    }

    fn matched(journey: &MonitoredJourney) -> (String, MatchedBy) {
        let gtfs = gtfs();
        let days = service_days(MIDNIGHT + 8 * 3600, &CANDIDATE_DAY_OFFSETS);
        let matched = match_trip(&gtfs, &days, journey);
        (matched.key(), matched.by)
    }

    #[test]
    fn matches_by_decreasing_reliability() {
        let mut journey = journey(8 * 3600);
        journey.origin_stop_ref = "AAAA01".into();
        assert_eq!(matched(&journey), ("T1:20261222".into(), MatchedBy::OriginDeparture));
        journey.origin_stop_ref = "CCCC01".into();
        assert_eq!(matched(&journey), ("T1:20261222".into(), MatchedBy::Departure));
        journey.journey_name = "T2".into();
        assert_eq!(matched(&journey), ("T2:20261222".into(), MatchedBy::TripId));
    }

    #[test]
    fn unknown_trips_are_extra() {
        let gtfs = gtfs();
        let extra = match_trip(&gtfs, &[], &journey(24 * 3600 + 1800));
        assert!(extra.trip.is_none() && extra.ends_at().is_none());
        assert_eq!((extra.trip_id.as_str(), extra.route_id.as_str()), ("unknown", "5"));
        // Partie à 00 h 30, elle relève du service de la veille.
        assert_eq!(extra.service_date.date, "20261222");
        assert_eq!(extra.start_time.as_deref(), Some("24:30:00"));
    }
}

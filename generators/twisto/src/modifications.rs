//! Décrit, au moyen du système de modifications de course, ce que la course annoncée fait de plus ou de moins que son
//! horaire théorique.
//!
//! Le SAE annonce parfois des arrêts que la course du GTFS ne dessert pas : renfort passant par une antenne, déviation de
//! chantier, prolongement au-delà du terminus. Un `stop_time_update` ne sait pas les porter, puisqu'il ne peut désigner
//! qu'un arrêt de la course théorique. Le message `TripModifications` est fait pour ça : il remplace une tranche d'arrêts
//! de la course d'origine par une suite d'arrêts de remplacement.
//!
//! Ce qui est publié reste volontairement étroit : seuls les écarts comportant au moins un arrêt supplémentaire donnent
//! lieu à une modification. Une suppression isolée continue de se dire par un `stop_time_update` à `SKIPPED`, que tous les
//! consommateurs comprennent, là où `TripModifications` reste expérimental.
//!
//! Deux choses ne sont volontairement pas déclarées :
//!
//!  - le **tracé** de la course modifiée (`shape_id`) : la source ne publie que des points d'arrêt ;
//!  - le **retard propagé** (`propagated_modification_delay`) : le `TripUpdate` porte déjà l'heure prévue de chacun des
//!    arrêts qui suivent, ce qui est plus juste qu'un décalage uniforme.

use gtfsrt_common::gtfs_rt::{Modification, ReplacementStop, SelectedTrips, StopSelector, TripModifications};

use crate::{
    calls::{Resolution, ResolvedCall},
    config::FEED_PREFIX,
    gtfs::TripStop,
    matching::TripMatch,
    siri::{MonitoredCall, MonitoredJourney},
};

/// Les arrêts annoncés sont désignés par leur indice dans la course résolue.
pub struct BuiltModifications {
    /// `None` lorsque la course annoncée ne s'écarte pas de l'horaire théorique, ou qu'il n'y a rien à en dire.
    pub entity: Option<TripModifications>,
    /// Pour chaque arrêt annoncé, si les modifications en rendent compte : les ajouts comme les suppressions qu'ils
    /// entraînent.
    pub described: Vec<bool>,
    /// Les arrêts supplémentaires qu'aucune modification n'a su décrire, pour le journal.
    pub undescribed: Vec<usize>,
}

impl BuiltModifications {
    pub fn none(resolved: &[ResolvedCall]) -> Self {
        Self { entity: None, described: vec![false; resolved.len()], undescribed: Vec::new() }
    }
}

/// Un écart entre deux arrêts de l'horaire théorique : ce qui s'y ajoute, et ce qui y disparaît.
#[derive(Default)]
struct Deviation {
    /// Dernier arrêt théorique desservi avant l'écart ; `None` si l'écart ouvre la liste annoncée.
    previous: Option<usize>,
    /// Premier arrêt théorique desservi après l'écart ; `None` si l'écart la termine.
    next: Option<usize>,
    /// Arrêts théoriques que la source annonce comme non desservis.
    dropped: Vec<usize>,
    /// Arrêts supplémentaires, dans l'ordre de la course.
    added: Vec<usize>,
    /// L'écart comporte un quai que le GTFS ignore : il n'est pas descriptible.
    opaque: bool,
}

pub fn build_modifications(
    journey: &MonitoredJourney,
    matched: &TripMatch,
    resolved: &[ResolvedCall],
) -> BuiltModifications {
    let mut built = BuiltModifications::none(resolved);
    let stops = matched.stops();
    if stops.is_empty() {
        return built;
    }

    let context = Context { journey, stops, resolved, midnight: matched.service_date.midnight };
    let mut modifications = Vec::new();
    for deviation in deviations(resolved) {
        let replaced = context.replaced_stops(&deviation);
        let Some(modification) = context.to_modification(&deviation, &replaced) else {
            built.undescribed.extend(deviation.added);
            continue;
        };

        modifications.push(modification);
        for index in deviation.added {
            built.described[index] = true;
        }
        for index in deviation.dropped {
            built.described[index] |= replaced.iter().any(|stop| stop.sequence == resolved[index].sequence);
        }
    }

    if !modifications.is_empty() {
        built.entity = Some(TripModifications {
            // Une seule course par entité : le SAE raisonne par véhicule. Le format veut par ailleurs qu'une course ne
            // soit jamais rattachée à deux modifications le même jour de service, ce que garantit l'identifiant.
            selected_trips: vec![SelectedTrips { trip_ids: vec![matched.trip_id.clone()], ..Default::default() }],
            service_dates: vec![matched.service_date.date.clone()],
            modifications,
            ..Default::default()
        });
    }
    built
}

/// L'identifiant sous lequel les modifications d'une course se publient, et que sa version modifiée cite.
pub fn modifications_id(matched: &TripMatch) -> String {
    format!("TM:{FEED_PREFIX}:{}", matched.key())
}

/// Découpe la course annoncée en écarts : chaque suite d'arrêts qui ne sont pas des arrêts desservis de l'horaire
/// théorique, entre les deux arrêts théoriques qui l'encadrent. Seuls sont retenus ceux qui comportent un arrêt
/// supplémentaire.
fn deviations(resolved: &[ResolvedCall]) -> Vec<Deviation> {
    let mut deviations = Vec::new();
    let mut current = Deviation::default();

    for (index, call) in resolved.iter().enumerate() {
        match (call.is_served(), call.resolution) {
            (true, Resolution::Gtfs | Resolution::Sequence) => {
                current.next = Some(index);
                deviations.push(current);
                current = Deviation { previous: Some(index), ..Default::default() };
            }
            (true, Resolution::Added) => current.added.push(index),
            (true, Resolution::Unknown) => current.opaque = true,
            (false, Resolution::Gtfs | Resolution::Sequence) => current.dropped.push(index),
            // Ni la course théorique ni la course réelle ne desservent cet arrêt : il n'apprend rien à personne.
            (false, Resolution::Added | Resolution::Unknown) => {}
        }
    }
    deviations.push(current);

    deviations.retain(|deviation| !deviation.added.is_empty());
    deviations
}

struct Context<'a> {
    journey: &'a MonitoredJourney,
    stops: &'a [TripStop],
    resolved: &'a [ResolvedCall<'a>],
    midnight: i64,
}

/// Ce que la modification remplace, et ce qu'elle met à la place.
struct Replacement {
    start: u32,
    end: Option<u32>,
    calls: Vec<usize>,
}

impl Context<'_> {
    /// Traduit un écart en une modification. `None` lorsqu'il n'est pas descriptible : un quai que le GTFS ignore ne peut
    /// pas être désigné comme arrêt de remplacement, et sans horaire il n'y a rien à quoi accrocher les arrêts ajoutés.
    fn to_modification(&self, deviation: &Deviation, replaced: &[&TripStop]) -> Option<Modification> {
        if deviation.opaque {
            return None;
        }

        let Replacement { start, end, calls } = self.replacement(deviation, replaced)?;
        let start_index = self.stops.iter().position(|stop| stop.sequence == start)?;

        // Le format compte les temps de parcours depuis l'arrêt qui PRÉCÈDE la tranche remplacée, ou depuis l'origine de
        // la course lorsque la tranche l'englobe.
        let reference_time = self.scheduled_time(&self.stops[start_index.saturating_sub(1)])?;

        Some(Modification {
            // Le rang ET le quai : le rang suffit au format, mais une course qui dessert deux fois le même quai ne laisse
            // ainsi aucun doute.
            start_stop_selector: Some(self.selector(start)),
            end_stop_selector: end.map(|end| self.selector(end)),
            replacement_stops: self.replacement_stops(&calls, reference_time, start_index == 0)?,
            last_modified_time: Some(self.journey.recorded_at as u64),
            ..Default::default()
        })
    }

    fn selector(&self, sequence: u32) -> StopSelector {
        let stop = self.stops.iter().find(|stop| stop.sequence == sequence);
        StopSelector { stop_sequence: Some(sequence), stop_id: stop.map(|stop| stop.stop_id.to_string()) }
    }

    /// Trois cas :
    ///
    ///  - des arrêts théoriques disparaissent : ils forment la tranche remplacée ;
    ///  - rien ne disparaît et la liste annoncée reprend après l'écart : les arrêts supplémentaires s'intercalent avant
    ///    l'arrêt théorique qui suit, que le format désigne alors seul, sans tranche à remplacer ;
    ///  - rien ne disparaît et la liste annoncée s'arrête là : la course se prolonge au-delà de son dernier arrêt
    ///    théorique desservi, qui se remplace par lui-même suivi des arrêts supplémentaires.
    ///
    /// `None` lorsque l'écart ne tient à aucun arrêt théorique : il n'y a alors rien à quoi le rattacher.
    fn replacement(&self, deviation: &Deviation, replaced: &[&TripStop]) -> Option<Replacement> {
        let added = deviation.added.clone();
        if let (Some(first), Some(last)) = (replaced.first(), replaced.last()) {
            return Some(Replacement { start: first.sequence, end: Some(last.sequence), calls: added });
        }
        if let Some(next) = deviation.next {
            return Some(Replacement { start: self.resolved[next].sequence, end: None, calls: added });
        }

        let previous = deviation.previous?;
        let sequence = self.resolved[previous].sequence;
        Some(Replacement { start: sequence, end: Some(sequence), calls: [vec![previous], added].concat() })
    }

    /// Les arrêts de l'horaire théorique que l'écart fait disparaître : tous ceux qui séparent les deux arrêts desservis
    /// qui l'encadrent, la source annonçant tout ce qui reste à desservir.
    ///
    /// Faute d'un des deux encadrements, seules les suppressions que la source déclare expressément sont retenues : sa
    /// liste peut s'arrêter avant la fin de la course, et rien ne dit alors que ce qui suit saute.
    fn replaced_stops(&self, deviation: &Deviation) -> Vec<&TripStop> {
        let sequence = |index: usize| self.resolved[index].sequence;
        let between = |test: &dyn Fn(u32) -> bool| self.stops.iter().filter(|stop| test(stop.sequence)).collect();

        if let (Some(previous), Some(next)) = (deviation.previous.map(sequence), deviation.next.map(sequence)) {
            return between(&|sequence| sequence > previous && sequence < next);
        }

        let dropped = || deviation.dropped.iter().copied().map(sequence);
        match (dropped().min(), dropped().max()) {
            (Some(from), Some(to)) => between(&|sequence| (from..=to).contains(&sequence)),
            _ => Vec::new(),
        }
    }

    /// Les arrêts de remplacement, chacun avec son temps de parcours depuis l'arrêt de référence. Le format veut cette
    /// suite strictement croissante, ce qu'une source qui arrondit à la minute ne garantit pas : elle est redressée
    /// seconde par seconde. Un temps négatif n'est toléré que lorsque la référence est l'origine de la course.
    fn replacement_stops(
        &self,
        calls: &[usize],
        reference_time: i64,
        reference_is_origin: bool,
    ) -> Option<Vec<ReplacementStop>> {
        let mut minimum = if reference_is_origin { i64::MIN } else { 1 };

        calls
            .iter()
            .map(|&index| {
                let ResolvedCall { call, stop_id, .. } = &self.resolved[index];
                let travel_time = (scheduled_call_time(call, self.journey.delay)? - reference_time).max(minimum);
                minimum = travel_time + 1;
                Some(ReplacementStop {
                    travel_time_to_stop: Some(travel_time as i32),
                    stop_id: Some(stop_id.to_string()),
                })
            })
            .collect()
    }

    /// L'horaire THÉORIQUE d'un arrêt de la course, en secondes epoch. Celui qu'annonce la source prime, et l'horaire du
    /// GTFS prend le relais pour un arrêt déjà desservi, dont la source ne dit plus rien.
    fn scheduled_time(&self, stop: &TripStop) -> Option<i64> {
        self.resolved
            .iter()
            .find(|resolved| resolved.is_scheduled() && resolved.sequence == stop.sequence)
            .and_then(|resolved| scheduled_call_time(resolved.call, self.journey.delay))
            .or_else(|| Some(self.midnight + stop.arrival.or(stop.departure)?))
    }
}

/// L'horaire théorique d'un arrêt annoncé, en secondes epoch. À défaut, l'heure prévue (ou constatée, parfois la seule
/// publiée) défalquée du retard de la course en tient lieu : c'est l'horaire qu'aurait eu cet arrêt sans le retard.
fn scheduled_call_time(call: &MonitoredCall, delay: Option<i64>) -> Option<i64> {
    call.aimed_arrival.or(call.aimed_departure).or_else(|| {
        let observed =
            call.expected_arrival.or(call.expected_departure).or(call.actual_arrival).or(call.actual_departure)?;
        Some(observed - delay.unwrap_or(0))
    })
}

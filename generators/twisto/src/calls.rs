//! Rapproche les arrêts annoncés de l'horaire théorique de la course.

use std::sync::Arc;

use crate::{
    gtfs::{AnnouncedStop, Gtfs, TripStop},
    matching::TripMatch,
    siri::{Boarding, MonitoredCall, MonitoredJourney},
};

/// Comment le quai annoncé a été rapproché de l'horaire théorique de la course.
#[derive(Clone, Copy, Debug, PartialEq)]
pub enum Resolution {
    /// La référence du SAE désigne un quai que la course dessert bien.
    Gtfs,
    /// Elle ne désigne rien que la course desserve, mais le quai qui occupe le rang annoncé est le même point d'arrêt.
    Sequence,
    /// Le quai existe dans le GTFS, mais la course ne le dessert pas : un arrêt supplémentaire, que le système de
    /// modifications de course sait décrire (cf. `modifications`).
    Added,
    /// Le GTFS ignore jusqu'au quai lui-même. Un identifiant qu'il ne porte pas ne renvoie à rien chez le consommateur,
    /// et l'arrêt n'est pas publié.
    Unknown,
}

/// Un arrêt annoncé, rapproché de l'horaire théorique de la course.
pub struct ResolvedCall<'a> {
    pub call: &'a MonitoredCall,
    /// Identifiant GTFS du quai, ou la référence du SAE en minuscules lorsque rien ne la rattache.
    pub stop_id: Arc<str>,
    /// Rang dans la course ; celui du GTFS pour un arrêt qu'elle dessert, celui du SAE sinon.
    pub sequence: u32,
    pub resolution: Resolution,
}

impl ResolvedCall<'_> {
    /// L'arrêt appartient à l'horaire théorique de la course, et son rang est celui du GTFS.
    pub fn is_scheduled(&self) -> bool {
        matches!(self.resolution, Resolution::Gtfs | Resolution::Sequence)
    }

    /// L'arrêt est bien desservi : ni supprimé, ni traversé sans s'arrêter.
    pub fn is_served(&self) -> bool {
        !self.call.cancelled && self.call.boarding != Boarding::PassThrough
    }
}

/// Rapproche chaque arrêt annoncé du GTFS, puis les remet dans l'ordre où la course les dessert : la source liste ses
/// arrêts SUPPRIMÉS après les autres.
///
/// C'est le rang qu'ANNONCE la source qui ordonne, non celui de l'horaire théorique : une course qui dessert un arrêt de
/// plus voit la source renuméroter tout ce qui suit, et le rang du GTFS y placerait l'arrêt supplémentaire après ceux
/// qu'il précède.
pub fn resolve_calls<'a>(gtfs: &Gtfs, journey: &'a MonitoredJourney, matched: &TripMatch) -> Vec<ResolvedCall<'a>> {
    let mut resolved: Vec<_> = journey.calls.iter().map(|call| resolve_call(gtfs, call, matched.stops())).collect();
    resolved.sort_by_key(|resolved| resolved.call.order);
    resolved
}

fn resolve_call<'a>(gtfs: &Gtfs, call: &'a MonitoredCall, stops: &[TripStop]) -> ResolvedCall<'a> {
    let stop_id = gtfs.resolve_stop_id(&call.stop_ref);
    let resolved = |stop_id: &Arc<str>, sequence, resolution| ResolvedCall {
        call,
        stop_id: stop_id.clone(),
        sequence,
        resolution,
    };

    if let Some(stop_id) = stop_id {
        // Course supplémentaire : aucun horaire théorique où se retrouver, ce qu'annonce la source fait foi.
        if stops.is_empty() {
            return resolved(stop_id, call.order, Resolution::Gtfs);
        }
        if let Some(sequence) = sequence_of(stops, stop_id, call.order) {
            return resolved(stop_id, sequence, Resolution::Gtfs);
        }
    }

    // Le quai annoncé ne figure pas dans l'horaire de la course, mais son rang y est, et c'est le même point d'arrêt :
    // le SAE et le GTFS ne numérotent pas toujours les quais de la même façon, et c'est l'identifiant du GTFS qui doit
    // être publié. Un quai d'un AUTRE arrêt, lui, est un arrêt supplémentaire, et le rang qu'il occupe ne lui
    // appartient pas.
    if let Some(at_order) = stops.iter().find(|stop| stop.sequence == call.order) {
        let announced =
            AnnouncedStop { stop_id: stop_id.map(|id| &**id), stop_ref: &call.stop_ref, name: &call.stop_name };
        if gtfs.same_station(announced, &at_order.stop_id) {
            return resolved(&at_order.stop_id, at_order.sequence, Resolution::Sequence);
        }
    }

    match stop_id {
        Some(stop_id) => resolved(stop_id, call.order, Resolution::Added),
        None => resolved(&call.stop_ref.to_lowercase().into(), call.order, Resolution::Unknown),
    }
}

/// Le rang d'un quai dans l'horaire théorique. Un quai desservi deux fois est départagé par le rang qu'annonce le SAE ; à
/// défaut, le premier passage l'emporte.
fn sequence_of(stops: &[TripStop], stop_id: &str, order: u32) -> Option<u32> {
    let mut sequences = stops.iter().filter(|stop| &*stop.stop_id == stop_id).map(|stop| stop.sequence);
    let first = sequences.next()?;
    Some(if first == order || sequences.any(|sequence| sequence == order) { order } else { first })
}

use std::sync::Arc;

use gtfsrt_common::gtfs_rt::{Position, VehiclePosition, VehicleStopStatus};
use gtfsrt_disruptions::detours::itinerary::{DetourItineraries, ItineraryStop, detoured_run};
use gtfsrt_disruptions::gtfs_rt::static_gtfs::StaticGtfs;
use gtfsrt_disruptions::gtfs_rt::trip_schedules::Schedule;
use gtfsrt_disruptions::utils::collections::{Id, Map};
use gtfsrt_disruptions::utils::geometry::{Polyline, Window, coordinates_of, project_on_shape};
use serde::{Deserialize, Serialize};

use crate::config::{
    INCOMING_AT_RADIUS, MAX_SHAPE_OFFSET, MAX_VEHICLE_SPEED, MIN_PROJECTION_REACH, PROJECTION_BACKTRACK,
    STOPPED_AT_RADIUS,
};

/// Où en est un véhicule sur sa course, tel que le feed l'annoncera.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct VehicleLocation {
    /// `None` sur un arrêt de substitution : il n'a pas de rang dans la course d'origine.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub current_stop_sequence: Option<i64>,
    pub stop_id: Id,
    pub current_status: i32,
}

impl VehicleLocation {
    /// Pose le prochain arrêt sur l'entrée du véhicule.
    pub fn apply(self, entity: &mut VehiclePosition) {
        entity.current_stop_sequence = self.current_stop_sequence.map(|sequence| sequence as u32);
        entity.stop_id = Some(self.stop_id.to_string());
        entity.current_status = Some(self.current_status);
    }
}

/// Ce que le locator retient d'un véhicule d'un relevé à l'autre.
#[derive(Clone, Debug, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct LocatedVehicle {
    /// Course sur laquelle la localisation a été faite : elle ne vaut sur aucune autre.
    pub trip_id: Id,
    /// Abscisse curviligne du dernier projeté retenu, en kilomètres.
    pub distance: f64,
    /// Le trajet sur lequel `distance` se mesure : le `shape_id` de la course, ou l'itinéraire dévié
    /// qu'elle suivait (cf. `DetourItinerary.key`). Absent des états d'avant les déviations, où c'était
    /// toujours la shape de la course.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub shape_key: Option<String>,
    pub location: VehicleLocation,
    /// Instant de ce relevé, en secondes epoch.
    pub at: i64,
}

/// Situe un véhicule sur sa course à partir de sa seule position, en la projetant sur la shape du
/// GTFS statique.
///
/// Le flux source annonce bien un `current_stop_sequence` et un `stop_id`, mais on ne s'en sert plus :
/// il les tait ou les fausse à sa guise, et surtout, un véhicule qu'on ne sait pas vérifier ne voit
/// plus que sa position rafraîchie (cf. `VehicleRegistry`) — son prochain arrêt resterait figé sur
/// celui du dernier relevé vérifié, parfois pendant des dizaines de minutes. Le calculer nous-mêmes,
/// toujours, met les deux cas sur le même pied.
///
/// Le tracé du GTFS porte l'abscisse curviligne de chacun de ses points, et l'horaire théorique celle
/// de chacun de ses arrêts : situer le véhicule revient donc à projeter sa position sur la polyligne,
/// puis à chercher le premier arrêt qu'il n'a pas encore dépassé.
///
/// Rien n'y périme : c'est le registre qui décide de ce qui reste diffusé.
///
/// Une course que le feed déclare déviée (cf. `build_detour_entities`) se suit sur son itinéraire
/// dévié : le trajet recousu, et ses arrêts modifications appliquées — les arrêts supprimés n'y sont
/// plus, les arrêts de substitution y sont. Sans quoi le véhicule, sorti de l'itinéraire d'origine,
/// resterait accroché à l'arrêt d'avant la déviation jusqu'à le rejoindre.
///
/// `restored` reprend les projetés du dernier arrêt du producteur (cf. `load_state`) : sans eux, la
/// fenêtre de plausibilité repartirait grande ouverte et une shape qui repasse au même endroit
/// pourrait situer le véhicule à l'autre bout de sa course.
#[derive(Default)]
pub struct VehicleLocator {
    located: Map<Id, LocatedVehicle>,
}

impl VehicleLocator {
    pub fn new(restored: Map<Id, LocatedVehicle>) -> Self {
        Self { located: restored }
    }

    /// L'état du locator, tel qu'il sera réécrit sur disque.
    pub fn snapshot(&self) -> &Map<Id, LocatedVehicle> {
        &self.located
    }

    /// Quand le véhicule a été situé sur `trip_id` pour la dernière fois, en secondes epoch, ou `None`
    /// s'il ne l'a jamais été — ou plus depuis qu'on l'a situé sur une autre course.
    pub fn located_at(&self, vehicle_id: &str, trip_id: &str) -> Option<i64> {
        self.located.get(vehicle_id).filter(|previous| *previous.trip_id == *trip_id).map(|previous| previous.at)
    }

    /// Le prochain arrêt du véhicule sur `trip_id`, ou `None` quand on ne sait pas le situer et qu'on n'a
    /// rien de plus ancien à proposer. `position` est celle qui sera publiée, c'est-à-dire celle du
    /// dernier mouvement constaté (cf. `MovementTracker`).
    pub fn locate(
        &mut self,
        gtfs: &StaticGtfs,
        itineraries: &DetourItineraries,
        vehicle_id: &Id,
        trip_id: &str,
        position: &Position,
        now_seconds: i64,
    ) -> Option<VehicleLocation> {
        // Le dernier calcul ne vaut que sur la course où il a été fait : sur une autre, il désignerait
        // un arrêt d'un tout autre itinéraire.
        let previous = self.located.get(vehicle_id).filter(|previous| *previous.trip_id == *trip_id);
        let remembered = || previous.map(|previous| previous.location.clone());

        // Course absente du GTFS statique, ou tracé introuvable : rien sur quoi projeter.
        let Some(route) = route_of(gtfs, itineraries, trip_id, now_seconds).filter(Route::is_served) else {
            return remembered();
        };

        let window = plausible_window(previous, route.shape_key, now_seconds);
        let projection = project_on_shape(route.shape, coordinates_of(position), window);

        // Loin de son tracé : le véhicule est dévié, son relevé est aberrant, ou la course qu'on lui
        // prête n'est pas la sienne. Le prochain arrêt qu'on en tirerait ne voudrait rien dire.
        let Some(projection) = projection.filter(|projection| projection.offset <= MAX_SHAPE_OFFSET) else {
            return remembered();
        };
        let Some(location) = next_stop(&route.stops, projection.distance) else { return remembered() };

        let located = LocatedVehicle {
            trip_id: trip_id.into(),
            distance: projection.distance,
            shape_key: Some(route.shape_key.to_owned()),
            location: location.clone(),
            at: now_seconds,
        };
        self.located.insert(vehicle_id.clone(), located);
        Some(location)
    }
}

/// Vrai si la course a un tracé sur lequel situer un véhicule — le dévié, s'il y en a un.
pub fn has_route(gtfs: &StaticGtfs, itineraries: &DetourItineraries, trip_id: &str, now_seconds: i64) -> bool {
    route_of(gtfs, itineraries, trip_id, now_seconds).is_some_and(|route| route.is_served())
}

struct Route<'a> {
    shape: &'a Arc<Polyline>,
    stops: RouteStops<'a>,
    shape_key: &'a str,
}

impl Route<'_> {
    fn is_served(&self) -> bool {
        match &self.stops {
            RouteStops::Detoured(stops) => !stops.is_empty(),
            RouteStops::Scheduled(stops) => !stops.is_empty(),
        }
    }
}

enum RouteStops<'a> {
    Detoured(&'a [ItineraryStop]),
    Scheduled(Schedule<'a>),
}

/// Le trajet que suit la course en ce moment, et ses arrêts : son itinéraire dévié si le feed la
/// déclare modifiée, sinon sa shape et son horaire théoriques.
fn route_of<'a>(
    gtfs: &'a StaticGtfs,
    itineraries: &'a DetourItineraries,
    trip_id: &str,
    now_seconds: i64,
) -> Option<Route<'a>> {
    if let Some(detoured) = detoured_run(itineraries, trip_id, now_seconds) {
        let itinerary = &*detoured.itinerary;
        let stops = RouteStops::Detoured(&itinerary.stops);
        return Some(Route { shape: &itinerary.shape, stops, shape_key: &itinerary.key });
    }

    let meta = gtfs.trips.get(trip_id)?;
    let shape = gtfs.shapes.get(&meta.shape_id)?;
    let stops = RouteStops::Scheduled(gtfs.trip_stop_sequences.get(trip_id)?);
    Some(Route { shape, stops, shape_key: &meta.shape_id })
}

/// La plage d'abscisses où le véhicule peut raisonnablement se trouver, compte tenu d'où on l'a laissé
/// et du temps écoulé depuis. Elle départage les projetés d'une shape qui repasse au même endroit, que
/// la seule position laisse également plausibles.
///
/// `None` sans point de départ — premier relevé, course changée, ou déviation qui commence ou s'achève
/// en cours de route : la dernière abscisse se mesurait sur un autre trajet. Toute la shape est alors
/// ouverte, faute de mieux.
fn plausible_window(previous: Option<&LocatedVehicle>, shape_key: &str, now_seconds: i64) -> Option<Window> {
    let previous = previous?;
    // Un état d'avant les déviations ne disait pas son trajet : c'était celui de la course.
    if previous.shape_key.as_deref().is_some_and(|key| key != shape_key) {
        return None;
    }

    let elapsed = (now_seconds - previous.at).max(0) as f64;
    let reach = MIN_PROJECTION_REACH.max(elapsed * MAX_VEHICLE_SPEED);
    Some(Window { from: previous.distance - PROJECTION_BACKTRACK, to: previous.distance + reach })
}

/// Le premier arrêt de la course que le véhicule n'a pas encore dépassé, et ce qu'il y fait.
///
/// Il reste « à quai » jusqu'à `STOPPED_AT_RADIUS` au-delà du point d'arrêt : la dérive GPS l'y
/// pousse volontiers de quelques mètres, et sans cette marge il annoncerait l'arrêt suivant portes
/// encore ouvertes. Passé le dernier arrêt, il y reste accroché — c'est son terminus, il n'ira pas
/// plus loin.
fn next_stop(stops: &RouteStops, distance: f64) -> Option<VehicleLocation> {
    let ahead = |at: f64| at >= distance - STOPPED_AT_RADIUS;
    let (stop_id, stop_sequence, at) = match stops {
        RouteStops::Detoured(stops) => {
            let stop = stops.iter().find(|stop| ahead(stop.distance)).or(stops.last())?;
            (&stop.stop_id, stop.stop_sequence, stop.distance)
        }
        RouteStops::Scheduled(stops) => {
            let stop = stops.iter().find(|stop| ahead(stop.distance)).or(stops.last())?;
            (stop.stop_id, Some(stop.stop_sequence), stop.distance)
        }
    };
    if !at.is_finite() {
        return None;
    }

    let remaining = at - distance;
    let current_status = if remaining <= STOPPED_AT_RADIUS {
        VehicleStopStatus::StoppedAt as i32
    } else if remaining <= INCOMING_AT_RADIUS {
        VehicleStopStatus::IncomingAt as i32
    } else {
        VehicleStopStatus::InTransitTo as i32
    };
    Some(VehicleLocation { current_stop_sequence: stop_sequence, stop_id: stop_id.clone(), current_status })
}

use std::cmp::Reverse;

use gtfsrt_common::gtfs_rt::{Position, TripDescriptor, VehiclePosition};
use gtfsrt_disruptions::utils::collections::{Id, Map};
use rustc_hash::FxHashSet;
use serde::{Deserialize, Serialize};

use super::vehicle_locator::VehicleLocation;
use crate::config::{DEPARTURE_GRACE, VEHICLE_MEMORY_DURATION, VEHICLE_STALENESS};

/// Vrai tant que la course dont le départ est donné n'a pas dépassé son heure de plus de
/// [`DEPARTURE_GRACE`] : le véhicule qui l'assure est alors à son terminus, en attente ou tout juste
/// parti, et son immobilité ne prouve rien contre lui. `None` pour un véhicule qui n'attend rien —
/// sans course, ou sur une course dont l'horaire est inconnu.
///
/// C'est la seule exception aux durées qui règlent la vie d'une entrée, et elle vaut pour toutes : ni
/// [`VEHICLE_STALENESS`], ni [`VEHICLE_MEMORY_DURATION`], ni la limite d'immobilité du suivi des
/// mouvements ne court contre un véhicule qui attend son départ. Un service qui reprend dans une heure
/// et demie le laisse donc dans le feed une heure et demie durant, là où le voyageur l'attend.
pub fn awaits_departure(departs_at: Option<i64>, now_seconds: i64) -> bool {
    departs_at.is_some_and(|departs_at| now_seconds - departs_at <= DEPARTURE_GRACE)
}

/// Ce que le registre retient d'un véhicule entre deux relevés.
#[derive(Clone, Debug, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct RegisteredVehicle {
    /// L'entrée telle qu'elle sera émise, position et horodatage compris.
    pub entity: VehiclePosition,
    /// Date du dernier mouvement constaté, en secondes epoch — celle que porte `entity.timestamp`.
    ///
    /// C'est elle, et non la date du dernier relevé, qui gouverne la vie de l'entrée : la source
    /// continue d'annoncer un véhicule garé pour la journée, et le dater sur ses relevés le laisserait
    /// dans le feed avec la course de son service du matin.
    pub moved_at: i64,
    /// Départ de la course que porte l'entrée, en secondes epoch. `None` lorsqu'on ne le connaît pas, et
    /// pour un véhicule publié sans course (haut-le-pied) : il n'attend rien.
    ///
    /// Il tempère `moved_at` : un véhicule qui patiente à son terminus est immobile sans être perdu, et
    /// son entrée lui survit jusqu'à [`DEPARTURE_GRACE`] après son départ.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub departs_at: Option<i64>,
    /// Quand la course que porte l'entrée lui a été attribuée, en secondes epoch : la publication qui l'a
    /// posée, et non les suivantes qui la confirment. `None` sans course, et pour une entrée relue
    /// d'avant ce champ — elle passe alors pour la plus ancienne (cf. [`VehicleRegistry::dedupe`]).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub assigned_at: Option<i64>,
    /// Date jusqu'à laquelle l'entrée reste émise quoi qu'il arrive, en secondes epoch : l'arrivée de la
    /// course sur laquelle on a soi-même basculé un véhicule que la source a perdu (cf.
    /// [`VehicleRegistry::hold_until`]). `None` hors de ce cas. Une publication la remet à zéro, comme
    /// le retrait de la course.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub held_until: Option<i64>,
}

impl RegisteredVehicle {
    /// Sa course et la journée de celle-ci, s'il en porte une rattachée à une journée.
    fn run(&self) -> Option<(&str, &str)> {
        let trip = self.entity.trip.as_ref()?;
        Some((filled(&trip.trip_id)?, filled(&trip.start_date)?))
    }

    /// Vrai si l'entrée est encore émise : son dernier mouvement date de moins de `VEHICLE_STALENESS`,
    /// elle attend son départ, ou elle est gardée jusqu'à l'arrivée de sa course (cf. `hold_until`).
    fn is_publishable(&self, now_seconds: i64) -> bool {
        now_seconds - self.moved_at <= VEHICLE_STALENESS
            || awaits_departure(self.departs_at, now_seconds)
            || self.is_held(now_seconds)
    }

    /// Vrai tant que l'entrée est gardée dans le feed (cf. `RegisteredVehicle.held_until`).
    fn is_held(&self, now_seconds: i64) -> bool {
        self.held_until.is_some_and(|until| now_seconds <= until)
    }
}

fn filled(text: &Option<String>) -> Option<&str> {
    text.as_deref().filter(|text| !text.is_empty())
}

/// Un véhicule émis avec une course.
#[derive(Clone, Debug)]
pub struct Assignment {
    pub vehicle_id: Id,
    pub trip_id: Id,
    pub date: Id,
    pub assigned_at: i64,
    pub moved_at: i64,
}

/// Un véhicule qui a perdu sa course au profit d'un autre.
#[derive(Clone, Debug, PartialEq)]
pub struct Released {
    pub vehicle_id: Id,
    pub trip_id: Id,
    pub kept_by: Id,
}

/// Le registre des véhicules publiés. À la différence du store qu'il remplace, il n'est pas vidé à
/// chaque relevé : une entrée y survit à l'absence du véhicule dans le flux source, et à l'incapacité
/// de vérifier ce que la source en dit.
///
/// De là les deux écritures, qui traduisent les deux cas du workflow :
///
///  - `publish` pour un véhicule vérifié, dont on republie tout ce que la source annonce ;
///  - `refresh` pour un véhicule qu'on ne sait pas vérifier, dont on ne bouge que la position,
///    son horodatage et le prochain arrêt qui s'en déduit, la course restant celle du dernier passage
///    vérifié.
///
/// Et les deux durées : passé `VEHICLE_STALENESS` l'entrée cesse d'être émise, passé
/// `VEHICLE_MEMORY_DURATION` elle est oubliée. Ni l'une ni l'autre ne court toutefois contre un
/// véhicule qui attend son départ : tant que sa course n'a pas dépassé son heure de départ de
/// `DEPARTURE_GRACE`, son immobilité n'a rien d'anormal et son entrée reste (cf.
/// `awaits_departure`).
///
/// `restored` rend au registre les entrées du dernier arrêt du producteur (cf. `load_state`) : le
/// feed repart ainsi peuplé, et les véhicules trop vieux en sortent d'eux-mêmes au premier relevé.
#[derive(Default)]
pub struct VehicleRegistry {
    vehicles: Map<Id, RegisteredVehicle>,
}

impl VehicleRegistry {
    pub fn new(restored: Map<Id, RegisteredVehicle>) -> Self {
        Self { vehicles: restored }
    }

    /// L'état du registre, tel qu'il sera réécrit sur disque.
    pub fn snapshot(&self) -> &Map<Id, RegisteredVehicle> {
        &self.vehicles
    }

    /// Vrai si le véhicule a déjà été vu en circulation, c'est-à-dire publié au moins une fois.
    pub fn has(&self, vehicle_id: &str) -> bool {
        self.vehicles.contains_key(vehicle_id)
    }

    /// L'entrée du véhicule telle qu'elle sera émise, `None` s'il n'a jamais été publié.
    pub fn entity(&self, vehicle_id: &str) -> Option<&VehiclePosition> {
        self.vehicles.get(vehicle_id).map(|registered| &registered.entity)
    }

    /// Le descripteur de sa course, s'il en porte une.
    fn descriptor(&self, vehicle_id: &str) -> Option<&TripDescriptor> {
        self.entity(vehicle_id)?.trip.as_ref().filter(|trip| filled(&trip.trip_id).is_some())
    }

    /// La course actuellement retenue pour ce véhicule — celle sur laquelle situer sa position tant
    /// qu'on ne sait pas vérifier ce que la source en dit. `None` s'il n'a jamais été publié, ou s'il l'a
    /// été sans course (haut-le-pied).
    pub fn trip(&self, vehicle_id: &str) -> Option<&str> {
        self.descriptor(vehicle_id)?.trip_id.as_deref()
    }

    /// La course retenue pour ce véhicule et sa journée de service, `None` s'il n'en a pas (cf.
    /// [`VehicleRegistry::trip`]). Une course publiée sans journée — rattachée à aucune — n'en a pas non
    /// plus.
    pub fn run(&self, vehicle_id: &str) -> Option<(&str, &str)> {
        self.vehicles.get(vehicle_id)?.run()
    }

    /// Vrai si la course retenue pour ce véhicule est sur cette ligne et dans ce sens. Faux s'il n'a
    /// jamais été publié, ou s'il l'a été sans course (haut-le-pied).
    pub fn runs_on(&self, vehicle_id: &str, route_id: &str, direction_id: i64) -> bool {
        self.descriptor(vehicle_id).is_some_and(|trip| {
            trip.route_id.as_deref() == Some(route_id) && i64::from(trip.direction_id.unwrap_or(0)) == direction_id
        })
    }

    /// Le véhicule publié sur cette course de cette journée, hormis `except`, ou `None` si aucun ne
    /// l'est. Seule compte une entrée encore émise (cf. [`VehicleRegistry::publishable`]) : un véhicule
    /// sorti du feed ne tient plus rien.
    pub fn holder_of(&self, trip_id: &str, start_date: &str, except: &str, now_seconds: i64) -> Option<&Id> {
        let holds = |(vehicle_id, registered): &(&Id, &RegisteredVehicle)| {
            ***vehicle_id != *except
                && registered.run() == Some((trip_id, start_date))
                && registered.is_publishable(now_seconds)
        };
        self.vehicles.iter().find(holds).map(|(vehicle_id, _)| vehicle_id)
    }

    /// Retire au véhicule sa course, et ce qui s'en déduisait — quai, rang, départ attendu : un autre
    /// véhicule vient de la reprendre. Il reste publié sur sa position, sans course, jusqu'à ce que la
    /// source lui en confirme une.
    pub fn release(&mut self, vehicle_id: &str) {
        let Some(registered) = self.vehicles.get_mut(vehicle_id) else { return };
        registered.entity.trip = None;
        registered.entity.stop_id = None;
        registered.entity.current_stop_sequence = None;
        registered.entity.current_status = None;
        registered.departs_at = None;
        registered.assigned_at = None;
        registered.held_until = None;
    }

    /// Les véhicules émis qui portent une course, avec ce qu'il faut pour juger s'ils la tiennent
    /// encore : sa journée, quand elle leur a été attribuée, et leur dernier mouvement.
    pub fn assignments(&self, now_seconds: i64) -> Vec<Assignment> {
        let emitted = self.vehicles.iter().filter(|(_, registered)| registered.is_publishable(now_seconds));
        let assignments = emitted.filter_map(|(vehicle_id, registered)| {
            let (trip_id, date) = registered.run()?;
            Some(Assignment {
                vehicle_id: vehicle_id.clone(),
                trip_id: trip_id.into(),
                date: date.into(),
                assigned_at: registered.assigned_at.unwrap_or(0),
                moved_at: registered.moved_at,
            })
        });
        assignments.collect()
    }

    /// Garantit qu'aucune course n'est émise avec deux véhicules : le dernier à l'avoir reçue la garde,
    /// les autres la perdent (cf. [`VehicleRegistry::release`]). Les règles de `poll` empêchent qu'on
    /// l'attribue à un second véhicule, mais pas qu'un véhicule sorti du feed y revienne avec celle qu'un
    /// autre a reprise entre-temps : son rafraîchissement la lui laisse. Rend les véhicules qui l'ont
    /// perdue.
    ///
    /// Un véhicule de `relayed` garde toujours la sienne : elle est publiée telle que la source la dit (cf.
    /// `LEGACY_RELAYED_LINES`), fût-ce avec un autre.
    pub fn dedupe(&mut self, now_seconds: i64, relayed: &FxHashSet<Id>) -> Vec<Released> {
        let mut by_run: Map<(Id, Id), Vec<Assignment>> = Map::default();
        for assignment in self.assignments(now_seconds) {
            by_run.entry((assignment.trip_id.clone(), assignment.date.clone())).or_default().push(assignment);
        }

        let mut released = Vec::new();
        for mut holders in by_run.into_values().filter(|holders| holders.len() > 1) {
            holders.sort_by_key(|holder| Reverse((relayed.contains(&holder.vehicle_id), holder.assigned_at)));
            let kept_by = holders[0].vehicle_id.clone();
            let lost = holders.into_iter().skip(1).filter(|holder| !relayed.contains(&holder.vehicle_id));
            for Assignment { vehicle_id, trip_id, .. } in lost {
                self.release(&vehicle_id);
                released.push(Released { vehicle_id, trip_id, kept_by: kept_by.clone() });
            }
        }
        released
    }

    /// Garde l'entrée émise jusqu'à `until` (secondes epoch), immobile ou non : la course qu'on a
    /// soi-même prêtée à un véhicule perdu par la source court jusqu'à son arrivée, et lui avec. La
    /// prochaine publication lève la garde.
    pub fn hold_until(&mut self, vehicle_id: &str, until: i64) {
        if let Some(registered) = self.vehicles.get_mut(vehicle_id) {
            registered.held_until = Some(until);
        }
    }

    /// Retire les entrées d'une ligne dont le véhicule n'est pas retenu par `keep`.
    pub fn retain_on(&mut self, on_line: impl Fn(&str) -> bool, keep: impl Fn(&Id) -> bool) {
        self.vehicles.retain(|vehicle_id, registered| {
            let route_id = registered.entity.trip.as_ref().and_then(|trip| trip.route_id.as_deref());
            !route_id.is_some_and(&on_line) || keep(vehicle_id)
        });
    }

    /// Remplace intégralement l'entrée du véhicule par ce que la source vient d'en dire.
    ///
    /// `departs_at` est le départ de la course publiée, en secondes epoch ; il vaut `None` quand on ne le
    /// connaît pas, et pour un véhicule publié sans course.
    pub fn publish(&mut self, vehicle_id: &Id, entity: VehiclePosition, moved_at: i64, departs_at: Option<i64>) {
        let run = |entity: &VehiclePosition| {
            let trip = entity.trip.as_ref()?;
            Some((filled(&trip.trip_id)?.to_owned(), trip.start_date.clone()))
        };
        let assigned_at = run(&entity).and_then(|current| match self.vehicles.get(vehicle_id) {
            Some(previous) if run(&previous.entity) == Some(current) => previous.assigned_at,
            _ => Some(moved_at),
        });
        let registered = RegisteredVehicle { entity, moved_at, departs_at, assigned_at, held_until: None };
        self.vehicles.insert(vehicle_id.clone(), registered);
    }

    /// Ne bouge que la position, sa date et le prochain arrêt qui s'en déduit pour un véhicule déjà
    /// connu ; la course, elle, reste celle que le dernier relevé vérifié avait posée. Renvoie faux
    /// lorsque le véhicule n'a jamais été publié : il n'y a alors rien à rafraîchir.
    ///
    /// `location` vaut `None` quand on n'a pas su situer le véhicule sur sa course : le quai, le rang et
    /// le statut restent alors ceux du dernier calcul réussi, faute de mieux.
    pub fn refresh(
        &mut self,
        vehicle_id: &str,
        position: Position,
        moved_at: i64,
        occupancy_status: Option<i32>,
        location: Option<VehicleLocation>,
    ) -> bool {
        let Some(registered) = self.vehicles.get_mut(vehicle_id) else { return false };
        registered.entity.position = Some(position);
        registered.entity.timestamp = Some(moved_at as u64);
        registered.entity.occupancy_status = occupancy_status;
        if let Some(location) = location {
            location.apply(&mut registered.entity);
        }
        registered.moved_at = moved_at;
        true
    }

    /// Oublie les véhicules dont le dernier mouvement remonte à plus de [`VEHICLE_MEMORY_DURATION`],
    /// hormis ceux qui attendent encore leur départ.
    pub fn prune(&mut self, now_seconds: i64) -> usize {
        let known = self.vehicles.len();
        self.vehicles.retain(|_, registered| {
            now_seconds - registered.moved_at <= VEHICLE_MEMORY_DURATION
                || awaits_departure(registered.departs_at, now_seconds)
                || registered.is_held(now_seconds)
        });
        known - self.vehicles.len()
    }

    /// Les entrées à émettre : celles dont le dernier mouvement date de moins de [`VEHICLE_STALENESS`],
    /// et celles qui attendent leur départ. Les autres restent en mémoire sans être diffusées — un
    /// véhicule que la source a lâché sort ainsi du feed de lui-même, et un véhicule à l'arrêt une fois
    /// passée l'heure à laquelle il aurait dû repartir.
    pub fn publishable(&self, now_seconds: i64) -> impl Iterator<Item = (&Id, &VehiclePosition)> {
        let emitted = self.vehicles.iter().filter(move |(_, registered)| registered.is_publishable(now_seconds));
        emitted.map(|(vehicle_id, registered)| (vehicle_id, &registered.entity))
    }
}

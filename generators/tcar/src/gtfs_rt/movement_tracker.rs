use gtfsrt_common::gtfs_rt::Position;
use gtfsrt_disruptions::utils::collections::{Id, Map};
use gtfsrt_disruptions::utils::geometry::{Coordinates, coordinates_of};
use serde::{Deserialize, Serialize};

use crate::config::IMMOBILITY_LIMIT;

/// Flux d'où vient une position. Les deux ne relèvent jamais exactement la même coordonnée pour un
/// même véhicule : leurs empreintes ne se mélangent pas (cf. `TrackedVehicle`).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum PositionSource {
    Astuce,
    Cityway,
}

/// Ce que le suivi retient d'un véhicule pour un flux donné.
#[derive(Clone, Debug, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct PositionReading {
    /// Empreinte de la dernière position distincte relevée sur ce flux.
    pub signature: String,
    /// La position de ce dernier mouvement, telle qu'elle sera republiée.
    pub position: Position,
    /// Horodatage source du dernier mouvement constaté sur ce flux, en secondes epoch. `None` tant
    /// qu'aucun mouvement n'a été constaté : la date de la source ne le remplace jamais, c'est
    /// précisément elle qu'on refuse de croire.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub moved_at: Option<i64>,
}

/// Ce que le suivi retient d'un véhicule d'un relevé à l'autre.
#[derive(Clone, Debug, Default, Serialize, Deserialize)]
pub struct TrackedVehicle {
    readings: Readings,
}

/// Une empreinte par flux. Deux sources ne donnent jamais exactement les mêmes coordonnées : sous
/// une empreinte unique, chaque bascule de l'une à l'autre passerait pour un mouvement et
/// réhorodaterait le véhicule à tort.
#[derive(Clone, Debug, Default, Serialize, Deserialize)]
struct Readings {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    astuce: Option<PositionReading>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    cityway: Option<PositionReading>,
}

impl Readings {
    /// Le mouvement le plus récent, tous flux confondus.
    fn last_moved_at(&self) -> Option<i64> {
        [&self.astuce, &self.cityway].into_iter().flatten().filter_map(|reading| reading.moved_at).max()
    }
}

#[derive(Clone, Debug, PartialEq)]
pub enum Movement {
    /// Aucun mouvement constaté depuis le démarrage : rien ne dit que le véhicule roule, on n'en publie
    /// rien. C'est le cas de sa première apparition, et de tous les relevés qui suivent tant qu'il n'a
    /// pas bougé.
    Unproven,
    /// Le véhicule a bougé : la source dit vrai, ce relevé date bien de maintenant.
    Moved { position: Position, timestamp: i64 },
    /// Immobile depuis moins de `IMMOBILITY_LIMIT` : le reste de l'entrée se met à jour, mais la
    /// position et sa date restent celles du dernier mouvement constaté.
    Still { position: Position, timestamp: i64 },
    /// Immobile depuis plus longtemps, et sans départ à attendre : le véhicule est déconnecté, on n'en
    /// relaie plus rien.
    Frozen,
}

/// L'empreinte d'une position : ses coordonnées et son cap, écrits au plus court en double précision.
fn signature_of(position: &Position) -> String {
    let Coordinates { latitude, longitude } = coordinates_of(position);
    format!("{latitude},{longitude},{}", f64::from(position.bearing.unwrap_or(0.0)))
}

/// Date les positions d'après le mouvement réellement constaté.
///
/// La source réhorodate « maintenant » des véhicules qu'elle n'a plus au bout du fil : sa date ne dit
/// donc rien tant que la position n'a pas changé. Un véhicule éteint depuis des heures y paraît ainsi
/// relevé à la seconde, et le publier tel quel le ferait vivre indéfiniment chez le consommateur.
///
/// Le suivi compare donc chaque relevé au précédent, sur l'empreinte de sa position, et ne retient la
/// date de la source que lorsqu'elle accompagne un mouvement. Tant qu'un véhicule n'a pas bougé sous
/// les yeux du suivi, il n'a pas de date du tout : au démarrage, tout le parc que la source annonce
/// attend donc son premier mouvement pour entrer dans le feed, et non le relevé suivant.
///
/// La comparaison se fait flux par flux, la publication véhicule par véhicule : les positions de deux
/// sources ne coïncident jamais tout à fait, et les confondre fabriquerait un mouvement à chaque
/// bascule. Ce qui est constaté sur l'une vaut en revanche pour l'autre — un véhicule vu rouler reste
/// vu rouler, quel que soit le flux qui le relève ensuite.
///
/// Rien n'y périme : un véhicule qui assure un service le matin et repart le soir doit retrouver au
/// réveil l'empreinte qu'il avait laissée, faute de quoi il repasse par une première apparition et
/// perd un relevé. La péremption ne concerne que ce qui est publié (cf. `VehicleRegistry`).
///
/// `restored` reprend le suivi là où le dernier arrêt du producteur l'avait laissé (cf.
/// `load_state`) : sans lui, un redémarrage remettrait tout le parc en attente d'un premier
/// mouvement.
#[derive(Default)]
pub struct MovementTracker {
    tracked: Map<Id, TrackedVehicle>,
}

impl MovementTracker {
    pub fn new(mut restored: Map<Id, TrackedVehicle>) -> Self {
        // L'empreinte se refait sur la position relue : un état d'avant la simple précision en porte une
        // tirée de coordonnées plus fines, et tout le parc, véhicules éteints compris, passerait pour avoir bougé.
        for vehicle in restored.values_mut() {
            let Readings { astuce, cityway } = &mut vehicle.readings;
            for reading in [astuce, cityway].into_iter().flatten() {
                reading.signature = signature_of(&reading.position);
            }
        }
        Self { tracked: restored }
    }

    /// L'état du suivi, tel qu'il sera réécrit sur disque.
    pub fn snapshot(&self) -> &Map<Id, TrackedVehicle> {
        &self.tracked
    }

    /// Confronte le relevé au précédent du même flux et dit ce qu'il faut en faire. `timestamp` est
    /// la date brute de la source, en secondes epoch ; elle n'est retenue que si le véhicule a bougé.
    ///
    /// `awaiting_departure` dit qu'une course attend encore ce véhicule (cf. `awaits_departure`) : son
    /// immobilité s'explique alors d'elle-même — il patiente à son terminus — et la limite ne joue
    /// pas, quelle que soit la durée de l'attente.
    pub fn observe(
        &mut self,
        vehicle_id: &Id,
        source: PositionSource,
        position: Position,
        timestamp: i64,
        now_seconds: i64,
        awaiting_departure: bool,
    ) -> Movement {
        let signature = signature_of(&position);

        let readings = &mut self.tracked.entry(vehicle_id.clone()).or_default().readings;
        // Un véhicule vu bouger sur n'importe lequel des flux est un véhicule qui roule. Sans cela, sa
        // première apparition sur le second flux le ferait sortir du feed comme s'il venait d'être
        // découvert, alors qu'on le suit déjà depuis l'autre.
        let last_moved_at = readings.last_moved_at();
        let slot = match source {
            PositionSource::Astuce => &mut readings.astuce,
            PositionSource::Cityway => &mut readings.cityway,
        };

        // Première empreinte sur ce flux. Elle vaut constat si le véhicule est déjà prouvé par
        // ailleurs, et seulement dans ce cas : découvert par ce flux-là, il attend d'y bouger.
        let Some(previous) = slot else {
            let moved_at = last_moved_at.map(|_| timestamp);
            *slot = Some(PositionReading { signature, position, moved_at });
            return match last_moved_at {
                Some(_) => Movement::Moved { position, timestamp },
                None => Movement::Unproven,
            };
        };

        if previous.signature != signature {
            *previous = PositionReading { signature, position, moved_at: Some(timestamp) };
            return Movement::Moved { position, timestamp };
        }

        // Toujours à la place où on l'a trouvé au démarrage : il n'a jamais bougé sous nos yeux, et la
        // date que la source lui prête ne vaut pas constat. Il attend son premier mouvement.
        let Some(moved_at) = previous.moved_at else { return Movement::Unproven };

        // Immobile de longue date : la source a beau continuer d'en parler, elle ne le voit plus. On
        // s'en remet au mouvement le plus récent tous flux confondus — un flux qui perd le véhicule ne
        // doit pas le figer quand l'autre le voit rouler. À moins qu'une course ne l'attende : un
        // véhicule mis à quai deux heures avant son départ est immobile pour une raison qu'on connaît,
        // et il reste suivi jusqu'à ce qu'il reparte.
        let immobile_for = now_seconds - last_moved_at.unwrap_or(0);
        if immobile_for > IMMOBILITY_LIMIT && !awaiting_departure {
            return Movement::Frozen;
        }

        Movement::Still { position: previous.position, timestamp: moved_at }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_vehicle_at_rest_does_not_move_when_an_older_state_is_restored() {
        // Tel qu'on l'écrivait en double précision : Astuce au plus près du simple, Cityway plus fin.
        let state = r#"[
            ["1", {"readings": {"astuce": {"signature": "49.44309997558594,1.0993000268936157,90",
                "position": {"latitude": 49.44309997558594, "longitude": 1.0993000268936157, "bearing": 90}, "movedAt": 100}}}],
            ["2", {"readings": {"cityway": {"signature": "49.443123456789,1.099323456789,0",
                "position": {"latitude": 49.443123456789, "longitude": 1.099323456789, "bearing": 0}, "movedAt": 100}}}]
        ]"#;
        let restored: Vec<(Id, TrackedVehicle)> = serde_json::from_str(state).unwrap();
        let mut tracker = MovementTracker::new(restored.into_iter().collect());

        let at = |latitude: f64, longitude: f64, bearing: f32| Position {
            latitude: Some(latitude as f32),
            longitude: Some(longitude as f32),
            bearing: Some(bearing),
            ..Default::default()
        };
        let mut observe = |id: &str, source, position| tracker.observe(&id.into(), source, position, 200, 200, false);
        let still = |movement| matches!(movement, Movement::Still { timestamp: 100, .. });
        assert!(still(observe("1", PositionSource::Astuce, at(49.4431, 1.0993, 90.0))));
        assert!(still(observe("2", PositionSource::Cityway, at(49.443123456789, 1.099323456789, 0.0))));
        assert!(matches!(observe("2", PositionSource::Cityway, at(49.4435, 1.0993, 0.0)), Movement::Moved { .. }));
    }
}

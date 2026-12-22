use gtfsrt_disruptions::network::local_id;
use gtfsrt_disruptions::utils::collections::{Id, Map};
use serde::{Deserialize, Serialize};

use super::verify_vehicle::is_declared_destination;
use crate::config::VERIFICATION_STALENESS;

/// Ce que le verrou retient d'un véhicule.
#[derive(Clone, Debug, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct LineLock {
    /// Ligne au format du GTFS publié (« TCAR:91 »).
    pub route_id: Id,
    /// Dernière confirmation, en secondes epoch : publication sur cette ligne, ou girouette fraîche qui
    /// lui appartient.
    pub confirmed_at: i64,
}

/// Le verrou de ligne : la ligne sur laquelle chaque véhicule a été publié, et dont il ne bouge plus
/// tant que sa girouette reste l'une des destinations de cette ligne.
///
/// La girouette ne départage pas deux lignes qui partagent une destination : T1 et T5 vont toutes
/// deux à « Mont aux Malades », et le SAE, sur leur tronc commun, prête volontiers à un véhicule la
/// course de l'autre. Chacune des deux annonces passe alors la vérification. Le verrou départage par
/// l'historique : un véhicule publié sur T1 reste sur T1 tant que rien ne prouve qu'il en est sorti,
/// et le SAE qui le dit sur T5 n'est pas cru.
///
/// Il tombe dès qu'une girouette fraîche n'appartient plus à la ligne verrouillée — autre ligne,
/// retour au dépôt, girouette inconnue —, et le véhicule est alors libre de reprendre la ligne que la
/// vérification confirmera. Une girouette muette ou périmée ne prouve rien : elle ne lève pas le
/// verrou, mais elle ne le confirme pas non plus, et un verrou qu'aucune girouette n'est venue
/// confirmer depuis `VERIFICATION_STALENESS` tombe de lui-même (cf. `observe`).
///
/// Le verrou se pose à chaque publication (cf. `lock`), y compris quand la girouette ne
/// départageait pas : un véhicule qui sort du dépôt sur T5 vers Mont aux Malades est donc verrouillé
/// dès sa première publication, sans attendre de passer à Champlain. C'est un pari sur le SAE : il
/// prend sa course du conducteur au départ, et se trompe en route. S'il se trompait dès le départ, le
/// verrou garderait le véhicule sur la mauvaise ligne jusqu'au terminus — la girouette, en changeant,
/// l'en libérerait alors.
///
/// Le flux de vérification, lorsqu'il répond, passe avant le verrou (cf. `verify_vehicle`) : la ligne
/// qu'il confirme est publiée, et le verrou la suit.
///
/// `restored` rend au module les verrous du dernier arrêt du producteur (cf. `load_state`).
#[derive(Default)]
pub struct LineLocks {
    locks: Map<Id, LineLock>,
}

impl LineLocks {
    pub fn new(restored: Map<Id, LineLock>) -> Self {
        Self { locks: restored }
    }

    /// L'état des verrous, tel qu'il sera réécrit sur disque.
    pub fn snapshot(&self) -> &Map<Id, LineLock> {
        &self.locks
    }

    /// Confronte le verrou du véhicule à sa girouette et renvoie la ligne qui en sort, `None` s'il n'en a
    /// pas ou plus :
    ///
    ///  - girouette vide (instantané SAE muet ou périmé) : rien ne change, le verrou tient jusqu'à
    ///    [`VERIFICATION_STALENESS`] après sa dernière confirmation ;
    ///  - girouette qui appartient à la ligne verrouillée : le verrou est confirmé ;
    ///  - toute autre girouette, dépôt compris : le verrou est levé.
    pub fn observe(&mut self, vehicle_id: &str, destination_name: &str, now_seconds: i64) -> Option<Id> {
        let lock = self.locks.get_mut(vehicle_id)?;

        if now_seconds - lock.confirmed_at > VERIFICATION_STALENESS {
            self.locks.shift_remove(vehicle_id);
            return None;
        }

        if destination_name.is_empty() {
            return Some(lock.route_id.clone());
        }

        if !is_declared_destination(local_id(&lock.route_id), destination_name) {
            println!("\t🔓 {vehicle_id:<4}  {:<10} — déverrouillé, girouette \"{destination_name}\".", &*lock.route_id);
            self.locks.shift_remove(vehicle_id);
            return None;
        }

        lock.confirmed_at = now_seconds;
        Some(lock.route_id.clone())
    }

    /// Verrouille le véhicule sur la ligne où il vient d'être publié.
    pub fn lock(&mut self, vehicle_id: &Id, route_id: &Id, now_seconds: i64) {
        let lock = LineLock { route_id: route_id.clone(), confirmed_at: now_seconds };
        let previous = self.locks.insert(vehicle_id.clone(), lock);
        if previous.as_ref().is_none_or(|previous| previous.route_id != *route_id) {
            let instead = previous.map(|previous| format!(", au lieu de {}", previous.route_id)).unwrap_or_default();
            println!("\t🔒 {:<4}  {:<10} — verrouillé{instead}.", &**vehicle_id, &**route_id);
        }
    }

    /// Oublie les verrous qu'aucune girouette n'a confirmés depuis `VERIFICATION_STALENESS`.
    pub fn prune(&mut self, now_seconds: i64) {
        self.locks.retain(|_, lock| now_seconds - lock.confirmed_at <= VERIFICATION_STALENESS);
    }
}

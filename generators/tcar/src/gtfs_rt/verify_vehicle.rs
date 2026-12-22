use gtfsrt_disruptions::gtfs_rt::static_gtfs::StaticGtfs;
use gtfsrt_disruptions::gtfs_rt::stop_names::normalize_stop_name;
use gtfsrt_disruptions::utils::collections::Id;

use super::verification_feed::VerifiedVehicle;
use crate::config::{
    DEPOT_DESTINATIONS, DESTINATION_STOPS, LINE_DESTINATIONS, PULL_OUT_DESTINATIONS, PullOutDestination,
};

/// Ce que le flux source annonce d'un véhicule, réduit à ce que la vérification examine.
#[derive(Clone, Copy, Debug)]
pub struct ObservedVehicle<'a> {
    /// Ligne au format du GTFS publié (« TCAR:92 »), telle que la source l'écrit.
    pub route_id: &'a str,
    /// Numéro de ligne seul (« 92 »), clé de [`LINE_DESTINATIONS`].
    pub line_id: &'a str,
    pub direction_id: i64,
}

/// Ce qui a confirmé le véhicule : le flux de vérification, la girouette à défaut, ou les deux.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum VerifiedBy {
    Feed,
    Destination,
    Both,
}

#[derive(Clone, Debug, PartialEq)]
pub enum Verification {
    Valid(VerifiedBy),
    /// Le reste de ce que la vérification a relevé, la girouette, est à la main de l'appelant.
    Invalid {
        /// La ligne et le sens du flux de vérification, `None` s'il ignore le véhicule.
        verified: Option<(Id, i64)>,
        /// La ligne sur laquelle le véhicule est verrouillé, quand c'est le verrou seul qui écarte
        /// l'annonce : la girouette, elle, l'aurait laissée passer (cf. `LineLocks`).
        locked_route_id: Option<Id>,
    },
}

/// La girouette est-elle celle-ci, à la graphie près ? Une girouette vide n'est aucune destination.
fn shows(destination_name: &str, destinations: &[&str]) -> bool {
    let wanted = normalize_stop_name(destination_name);
    !wanted.is_empty() && destinations.iter().any(|name| normalize_stop_name(name) == wanted)
}

/// Vrai si le véhicule affiche un retour au dépôt. Le SAE continue de lui prêter une course, mais
/// elle ne mène plus personne nulle part : rien de ce qu'il en dit n'a à être republié.
pub fn is_depot_destination(destination_name: &str) -> bool {
    shows(destination_name, DEPOT_DESTINATIONS)
}

/// Confronte la ligne et le sens qu'annonce le flux source à deux sources indépendantes, dans cet
/// ordre :
///
///  1. le **flux de vérification** (Astuce), qui porte la ligne et le sens réels du véhicule. Dès
///     qu'il en a un relevé frais, il tranche seul : la ligne et le sens qu'il donne font foi, et
///     aucune girouette ne rattrape le véhicule qu'il dément ;
///  2. la **girouette** de l'instantané SAE, qui ne décide qu'à défaut — flux muet sur ce véhicule,
///     ou relevé périmé. Elle est confrontée aux destinations déclarées de la ligne annoncée : une
///     destination qui lui appartient vaut confirmation, faute de mieux.
///
///     Faute de mieux seulement : une destination que deux lignes partagent ne les départage pas
///     (« Mont aux Malades », T1 comme T5). Le **verrou de ligne** tranche alors : un véhicule
///     verrouillé sur une autre ligne que celle qu'annonce la source y reste, quand bien même la
///     girouette irait aux deux. Il n'est passé que verrou fait — c'est-à-dire tant que la girouette
///     appartient encore à la ligne verrouillée (cf. `LineLocks`).
///
/// Sans aucune des deux, le véhicule n'est pas publiable : rien ne confirme ce que la source annonce.
///
/// `verified` est `None` quand le flux ignore le véhicule ou que son relevé est périmé — les
/// deux revenant au même ; `destination_name` est vide dans les mêmes cas. Ces deux filtres sont
/// appliqués par l'appelant.
pub fn verify_vehicle(
    observed: ObservedVehicle,
    verified: Option<&VerifiedVehicle>,
    destination_name: &str,
    locked_route_id: Option<&Id>,
) -> Verification {
    let destination_matches = is_declared_destination(observed.line_id, destination_name);

    // Le flux de vérification tranche avant tout le reste : quand il situe le véhicule sur une autre
    // ligne ou dans l'autre sens, rien ne le rattrape — pas même une girouette propre à la ligne.
    if let Some(verified) = verified {
        if *verified.route_id != *observed.route_id || verified.direction_id != observed.direction_id {
            let verified = Some((verified.route_id.clone(), verified.direction_id));
            return Verification::Invalid { verified, locked_route_id: None };
        }
        return Verification::Valid(if destination_matches { VerifiedBy::Both } else { VerifiedBy::Feed });
    }

    // Muet sur ce véhicule, il laisse la girouette décider.
    if !destination_matches {
        return Verification::Invalid { verified: None, locked_route_id: None };
    }

    // La girouette appartient aussi à la ligne verrouillée — le verrou serait tombé sinon : elle ne
    // départage pas les deux lignes, et le véhicule reste sur celle où on l'a laissé.
    if let Some(locked) = locked_route_id.filter(|locked| ***locked != *observed.route_id) {
        return Verification::Invalid { verified: None, locked_route_id: Some(locked.clone()) };
    }

    Verification::Valid(VerifiedBy::Destination)
}

/// Vrai si la girouette figure parmi les destinations déclarées de sa ligne. Une ligne absente de la
/// table n'en a aucune : rien n'y est reconnu. C'est aussi ce qui tient le verrou de ligne (cf.
/// `LineLocks`).
pub fn is_declared_destination(line_id: &str, destination_name: &str) -> bool {
    let line = LINE_DESTINATIONS.iter().find(|(line, _)| *line == line_id);
    line.is_some_and(|(_, destinations)| shows(destination_name, destinations))
}

/// Le quai qu'impose la destination du SAE aux courses de cette ligne et de ce sens (cf.
/// [`DESTINATION_STOPS`]), ou `None` quand elle ne les départage pas : ligne ou sens absents de la
/// table, destination qui n'y figure pas, girouette inconnue ou absente.
pub fn destination_stop(route_id: &str, direction_id: i64, destination_name: &str) -> Option<&'static str> {
    let entry =
        DESTINATION_STOPS.iter().find(|entry| entry.route_id == route_id && entry.direction_id == direction_id)?;
    entry.stops.iter().find(|stop| shows(destination_name, stop.destinations)).map(|stop| stop.stop_id)
}

/// Vrai si la course ne dessert pas le quai qu'impose la destination du SAE : le métro affiché vers
/// Technopôle sur une course vers Georges Braque, ou vers « Boulingrin C » sur une course qui arrive au
/// quai B. Vrai aussi pour une girouette de mise en ligne sur une course de l'autre sens : le métro
/// affiché vers Europe sur une course vers Boulingrin (cf. `PULL_OUT_DESTINATIONS`). Faux quand la
/// destination ne départage rien (cf. `destination_stop`), et pour une course
/// que le GTFS ne décrit pas : rien ne permet alors de la dire fausse.
pub fn contradicts_destination(gtfs: &StaticGtfs, trip_id: &str, destination_name: &str) -> bool {
    let (Some(meta), Some(stops)) = (gtfs.trips.get(trip_id), gtfs.trip_stop_sequences.get(trip_id)) else {
        return false;
    };

    // Girouette de mise en ligne sur une course de l'autre sens : le véhicule sort du dépôt vers le départ
    // de la sienne, la course prêtée n'est que celle dont il emprunte le tracé.
    if pull_out_destination(&meta.route_id, destination_name)
        .is_some_and(|pull_out| pull_out.direction_id != meta.direction_id)
    {
        return true;
    }

    destination_stop(&meta.route_id, meta.direction_id, destination_name)
        .is_some_and(|required| !stops.stop_ids().iter().any(|stop_id| **stop_id == *required))
}

/// La mise en ligne qu'annonce cette girouette sur cette ligne (cf. [`PULL_OUT_DESTINATIONS`]) : le
/// sens et le premier arrêt de la course vers laquelle le véhicule sort du dépôt. `None` pour toute
/// autre girouette, et sans girouette.
pub fn pull_out_destination(route_id: &str, destination_name: &str) -> Option<&'static PullOutDestination> {
    let entries = PULL_OUT_DESTINATIONS.iter().filter(|entry| entry.route_id == route_id);
    entries.into_iter().find(|entry| shows(destination_name, &[entry.destination]))
}

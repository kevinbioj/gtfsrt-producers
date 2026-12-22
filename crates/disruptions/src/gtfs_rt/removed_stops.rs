//! Des noms d'arrêt que cite une info trafic aux quais du GTFS.

use std::sync::Arc;

use rustc_hash::FxHashMap;

use super::service_alerts::{AlertContribution, alert_number};
use super::static_gtfs::{OrderedStop, StaticGtfs};
use super::stop_names::{normalize_stop_name, stop_name_key, stop_name_matches, stop_name_tokens};
use crate::ai::analyze_alert::RemovedStop;
use crate::config::ServedStop;
use crate::network::Networks;
use crate::utils::collections::{Id, Map, Set};

/// Quais → ceux qu'une info trafic ne doit PAS faire sauter, par son numéro et par ligne.
pub type ServedStopIndex = FxHashMap<String, FxHashMap<&'static str, Set<Id>>>;

/// Les quais à sauter pour un arrêt supprimé (ou une plage « de X à Y ») sur une ligne/sens, rangés
/// par bucket de sens — `None` valant « les deux ». Rien à sauter, ou hors périmètre → aucune entrée.
///
/// Le versement dans l'index est laissé à l'appelant : les mêmes quais alimentent aussi le périmètre
/// des déviations, qui ne retient pas les mêmes alertes (cf. la passe commune de `analyzed_alerts`).
///
/// `served` porte les quais que l'alerte en cours ne doit pas faire sauter (cf. `SERVED_STOPS`) :
/// ils sont retranchés de chaque contribution.
pub fn resolve_removed_stop(
    gtfs: &StaticGtfs,
    removed_stop: &RemovedStop,
    route_id: &str,
    direction_id: Option<i64>,
    served: Option<&Set<Id>>,
) -> Vec<AlertContribution> {
    let mut contributions: Map<Option<i64>, Set<Id>> = Map::default();
    let route = gtfs.route_directions.get_key_value(route_id).map_or_else(|| Id::from(route_id), |(id, _)| id.clone());

    // Verse les quais retenus dans le bucket du sens, ceux que `served` rétablit en moins.
    let mut contribute = |bucket_direction: Option<i64>, stop_ids: &Set<Id>| {
        let mut kept = stop_ids.iter().filter(|stop_id| served.is_none_or(|served| !served.contains(*stop_id)));
        if let Some(first) = kept.next() {
            let bucket = contributions.entry(bucket_direction).or_default();
            bucket.insert(first.clone());
            bucket.extend(kept.cloned());
        }
    };

    resolve(gtfs, removed_stop, route_id, direction_id, &mut contribute);
    contributions
        .into_iter()
        .map(|(direction_id, stop_ids)| AlertContribution { route_id: route.clone(), direction_id, stop_ids })
        .collect()
}

fn resolve(
    gtfs: &StaticGtfs,
    removed_stop: &RemovedStop,
    route_id: &str,
    direction_id: Option<i64>,
    contribute: &mut impl FnMut(Option<i64>, &Set<Id>),
) {
    let start_name = normalize_stop_name(&removed_stop.stop_name);
    let directions = direction_id.map_or(vec![0, 1], |direction_id| vec![direction_id]);
    let network = gtfs.networks.of(route_id);
    let itineraries = |direction_id: i64| {
        let sequences = gtfs.route_stop_sequences.get(route_id).and_then(|directions| directions.get(&direction_id));
        sequences.map_or(&[][..], Vec::as_slice)
    };

    // Arrêt seul.
    if removed_stop.to_stop_name.is_empty() {
        // Match sur tout le réseau de la ligne, exact puis tolérant (chemin rapide).
        if let Some(resolved) = resolve_stop_ids(gtfs, &start_name, network) {
            contribute(direction_id, &resolved);
            return;
        }
        // Sinon, match flou dans le contexte de la ligne (ex. « Piscine » → « Piscine de Bihorel »).
        for direction_id in directions {
            let stops: Vec<OrderedStop> =
                itineraries(direction_id).iter().flat_map(|stops| stops.iter().cloned()).collect();
            let canonical = find_stop_index(&stops, &start_name).map(|index| &stops[index].name);
            if let Some(stop_ids) =
                canonical.and_then(|name| in_network(gtfs.networks, gtfs.stop_name_index.get(name), network))
            {
                contribute(Some(direction_id), &stop_ids);
            }
        }
        return;
    }

    // Plage : on détermine les arrêts entre les deux extrémités le long de l'itinéraire, puis on
    // supprime TOUS les quais de chaque nom (comme pour un arrêt seul) — robuste aux variantes de
    // quais empruntées par les différentes courses.
    //
    // Les noms de la plage sont calculés en RÉUNISSANT les deux sens, et tous les itinéraires de
    // chacun. Une extrémité peut n'être desservie que dans un sens (arrêt à quai unique, ex. « Église
    // Saint-Romain » sur la 22, absente du trajet retour) ou n'exister que sur une branche (le métro
    // vers Georges Braque) : le découpage échouerait alors et retomberait sur les seules extrémités,
    // perdant tous les arrêts intermédiaires. Le segment physique étant le même quel que soit le sens
    // de parcours, l'union donne le bon ensemble d'arrêts ; supprimer par nom ne touche de toute façon
    // que les quais réellement desservis par chaque course.
    let end_name = normalize_stop_name(&removed_stop.to_stop_name);
    let bounds = [start_name.clone(), end_name.clone()];

    // Un itinéraire qui ne porte qu'UNE des deux bornes est prolongé grâce aux lignes sœurs (cf.
    // `extend_range_names`) : sans cela, il ne perdrait que la borne qu'il dessert.
    let mut range_names: Set<Arc<str>> = Set::default();
    for direction_id in [0, 1] {
        for sequence in itineraries(direction_id) {
            let sliced = slice_range_names(sequence, &start_name, &end_name).or_else(|| {
                let sibling_range = sibling_range_names(gtfs, network, &start_name, &end_name);
                extend_range_names(sequence, &bounds, &sibling_range)
            });
            range_names.extend(sliced.into_iter().flatten().map(|stop| stop.name.clone()));
        }
    }
    let sliced = !range_names.is_empty();

    if removed_stop.interruption {
        // Circulation coupée : les véhicules font demi-tour aux points cités, qui restent desservis en
        // terminus provisoire. Seule saute la borne qui est DÉJÀ un terminus de la ligne — au-delà, il
        // n'y a plus rien à desservir (« métro interrompu entre JF Kennedy et Georges Braque » : Kennedy
        // devient le terminus, Georges Braque et les arrêts qui l'en séparent ne sont plus desservis).
        //
        // Sans itinéraire, on ne sait pas départager les bornes : ne rien annoncer vaut mieux que
        // supprimer un arrêt qui reste desservi. De même si la coupure ne laisse aucun arrêt entre deux
        // terminus provisoires voisins — le tronçon perdu ne contient alors aucun arrêt.
        if !sliced {
            return;
        }
        remove_provisional_termini(&mut range_names, gtfs, route_id, &bounds);
        if range_names.is_empty() {
            return;
        }
    }

    // Repli : aucune extrémité sur un itinéraire connu → on ne supprime que les extrémités citées.
    let names: Vec<Arc<str>> = if sliced { range_names.into_iter().collect() } else { bounds.to_vec() };
    let stop_ids: Set<Id> = names.iter().filter_map(|name| resolve_stop_ids(gtfs, name, network)).flatten().collect();
    if stop_ids.is_empty() {
        return;
    }
    for direction_id in directions {
        contribute(Some(direction_id), &stop_ids);
    }
}

/// Indexe la table `SERVED_STOPS` par info trafic et par ligne. Un quai que le GTFS courant ne
/// connaît pas — coquille, identifiant renuméroté — est ignoré : mieux vaut annoncer l'arrêt supprimé,
/// comme le veut l'info trafic, que de croire neutraliser une suppression sans rien neutraliser.
pub fn resolve_served_stops(served_stops: &[ServedStop], gtfs: &StaticGtfs) -> ServedStopIndex {
    let mut index = ServedStopIndex::default();
    for served_stop in served_stops {
        let routes = index.entry(alert_number(served_stop.alert_id).to_owned()).or_default();
        let stop_ids = routes.entry(served_stop.route_id).or_default();
        for stop_id in served_stop.stop_ids {
            match gtfs.stop_names.get_key_value(*stop_id) {
                Some((stop_id, _)) => drop(stop_ids.insert(stop_id.clone())),
                None => eprintln!("✘ Served stop ignored: unknown stop \"{stop_id}\"."),
            }
        }
    }
    index
}

/// Quais de ce réseau portant ce nom (déjà normalisé) : match exact, sinon rapprochement tolérant aux
/// approximations de la source (« Champs de Mars » → « Champ de Mars »). Une clé tolérante qui
/// recouvre plusieurs arrêts distincts est écartée — mieux vaut ne rien supprimer et laisser le
/// repli par itinéraire trancher que supprimer le mauvais arrêt.
///
/// Le GTFS porte trois réseaux, qui partagent bien des noms d'arrêt (« Hôtel de Ville ») : seul compte
/// celui de la ligne, sans quoi un homonyme d'Elbeuf rendrait ambigu un arrêt de Rouen.
fn resolve_stop_ids(gtfs: &StaticGtfs, normalized_name: &str, network: &str) -> Option<Set<Id>> {
    if let Some(exact) = in_network(gtfs.networks, gtfs.stop_name_index.get(normalized_name), network) {
        return Some(exact);
    }

    let names = gtfs.stop_key_index.get(&stop_name_key(normalized_name)).into_iter().flatten();
    let mut candidates = names.filter_map(|name| in_network(gtfs.networks, gtfs.stop_name_index.get(name), network));
    let only = candidates.next()?;
    if candidates.next().is_some() { None } else { Some(only) }
}

/// Les quais de ce réseau parmi `stop_ids`, ou `None` s'il n'y en a aucun.
fn in_network(networks: Networks, stop_ids: Option<&Set<Id>>, network: &str) -> Option<Set<Id>> {
    let kept: Set<Id> = stop_ids?.iter().filter(|stop_id| networks.of(stop_id) == network).cloned().collect();
    (!kept.is_empty()).then_some(kept)
}

/// Retire de la plage les bornes citées qui deviennent des TERMINUS PROVISOIRES : sur une circulation
/// interrompue, les véhicules s'y arrêtent au lieu de poursuivre. Une borne qui est déjà un terminus
/// de la ligne est conservée dans la plage — le service n'y va plus du tout.
fn remove_provisional_termini(range_names: &mut Set<Arc<str>>, gtfs: &StaticGtfs, route_id: &str, bounds: &[Arc<str>]) {
    // Noms des terminus de la ligne : première et dernière position de chacun de ses itinéraires.
    let sequences = gtfs.route_stop_sequences.get(route_id).into_iter().flat_map(|directions| directions.values());
    let termini: Set<&Arc<str>> = sequences
        .flatten()
        .flat_map(|sequence| [sequence.first(), sequence.last()])
        .flatten()
        .map(|stop| &stop.name)
        .collect();
    range_names.retain(|name| termini.contains(name) || !bounds.iter().any(|bound| stop_name_matches(bound, name)));
}

/// Les arrêts de l'itinéraire entre deux arrêts (inclus), quel que soit le sens de citation.
fn slice_range_names<'a>(sequence: &'a [OrderedStop], start_name: &str, end_name: &str) -> Option<&'a [OrderedStop]> {
    let start = find_stop_index(sequence, start_name)?;
    let end = find_stop_index(sequence, end_name)?;
    Some(&sequence[start.min(end)..=start.max(end)])
}

/// Les noms de la plage, relevés sur TOUS les itinéraires du réseau qui portent ses deux bornes : le
/// tronçon physique qu'elle désigne, quelle que soit la ligne qui le parcourt de bout en bout.
fn sibling_range_names(gtfs: &StaticGtfs, network: &str, start_name: &str, end_name: &str) -> Arc<Set<Arc<str>>> {
    // Les plages déjà relevées sur un GTFS : les mêmes infos trafic se rejouent à chaque relevé, et chaque
    // plage demande de rapprocher ses bornes de tous les arrêts de tous les itinéraires du réseau.
    gtfs.derived.sibling_ranges.0.get(&format!("{network}|{start_name}|{end_name}"), |_| {
        let routes = gtfs.route_stop_sequences.iter().filter(|(route_id, _)| gtfs.networks.of(route_id) == network);
        let sequences = routes.flat_map(|(_, directions)| directions.values()).flatten();
        let sliced = sequences.filter_map(|sequence| slice_range_names(sequence, start_name, end_name));
        Arc::new(sliced.flatten().map(|stop| stop.name.clone()).collect())
    })
}

/// La part de la plage que parcourt un itinéraire qui n'en porte qu'une borne : depuis celle-ci, les
/// arrêts consécutifs que le tronçon des lignes sœurs couvre aussi. « Théâtre des Arts à Saint-Hilaire »
/// sur la T1, qui finit à CHU Charles Nicolle sans passer par Saint-Hilaire : la T2 donne le tronçon,
/// et la T1 le suit de Théâtre des Arts jusqu'à son terminus.
///
/// La course qui quitte le tronçon avant l'autre borne n'en perd que ce qu'elle y a parcouru. Aucune
/// borne sur l'itinéraire, ou aucune ligne sœur qui porte les deux → `None`.
fn extend_range_names<'a>(
    sequence: &'a [OrderedStop],
    bounds: &[Arc<str>],
    sibling_range: &Set<Arc<str>>,
) -> Option<&'a [OrderedStop]> {
    if sibling_range.is_empty() {
        return None;
    }

    let index = bounds.iter().find_map(|bound| find_stop_index(sequence, bound))?;
    let covered = |stop: &&OrderedStop| sibling_range.contains(&stop.name);
    let before = sequence[..index].iter().rev().take_while(covered).count();
    let after = sequence[index + 1..].iter().take_while(covered).count();
    Some(&sequence[index - before..=index + after])
}

/// Position d'un arrêt (nom normalisé) dans un itinéraire, du candidat le plus fidèle au plus lâche.
/// Le rapprochement tolérant de [`stop_name_matches`] colle parfois à PLUSIEURS arrêts d'une même
/// ligne, et le premier rencontré n'est pas forcément le bon : sur la F8, « La Vielle » se retrouve
/// dans « Hôtel de Ville Belvédère » (`vielle` ↔ `ville`, une lettre d'écart) — situé bien avant le
/// vrai arrêt dans le sens aller, il élargissait la plage supprimée à tout le tronçon intermédiaire.
///
/// On essaie donc, dans l'ordre : le nom identique, puis le nom entier rapproché (même nombre de mots,
/// à une faute près par mot — « La Vielle » ↔ « La Vieille »), et seulement en dernier recours le
/// rapprochement d'un libellé abrégé dans un nom plus long (« Piscine » → « Piscine de Bihorel »).
/// `None` si aucun arrêt ne correspond.
fn find_stop_index(sequence: &[OrderedStop], normalized_name: &str) -> Option<usize> {
    let matches = |stop: &OrderedStop| stop_name_matches(normalized_name, &stop.name);
    let word_count = stop_name_tokens(normalized_name).len();
    let whole = |stop: &OrderedStop| stop_name_tokens(&stop.name).len() == word_count && matches(stop);
    sequence
        .iter()
        .position(|stop| *stop.name == *normalized_name)
        .or_else(|| sequence.iter().position(whole))
        .or_else(|| sequence.iter().position(matches))
}

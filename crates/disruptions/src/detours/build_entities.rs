use std::cmp::Reverse;
use std::fmt::Write as _;
use std::sync::{Arc, Mutex, PoisonError};

use gtfsrt_common::gtfs_rt::{
    FeedEntity, Modification as PublishedModification, ReplacementStop, SelectedTrips, Shape, Stop, StopSelector,
    TranslatedString, Translation, TripModifications,
};
use rustc_hash::{FxHashMap, FxHashSet};
use sha1::{Digest, Sha1};

use super::bounds::{SegmentBounds, range_on, removes_stops, targets};
use super::itinerary::{DetourItineraries, DetourItinerary, DetouredRun, ItineraryModification, build_itinerary};
use super::model::{DetourSegment, DetourTerminus, ProvisionalStop, provisional_stop_uid};
use super::modifications::ResolvedModification;
use super::splice_shape::{DrawnPath, SplicedShape, splice_shape};
use crate::ai::analyze_alert::AlertPeriod;
use crate::config::{
    FINISHED_TRIP_RETENTION, MAX_DETOUR_JUNCTION_OFFSET, TRIP_MODIFICATIONS_HORIZON, TRIP_MODIFICATIONS_ID_SALT,
};
use crate::gtfs_rt::alert_periods::periods_overlap;
use crate::gtfs_rt::service_alerts::republished_alert_id;
use crate::gtfs_rt::service_days::{service_days_between, trip_run};
use crate::gtfs_rt::skipped_stops::{CancelIndex, is_cancelled, passes_during};
use crate::gtfs_rt::static_gtfs::StaticGtfs;
use crate::gtfs_rt::trip_schedules::Schedule;
use crate::network::local_id;
use crate::utils::collections::{Id, Map, Set};
use crate::utils::geometry::Coordinates;
use crate::utils::polyline::{encode_polyline, round};
use crate::utils::time::local;

/// Un tronçon dévié prêt à être appliqué : un segment d'une déclaration, dont l'info trafic est en
/// vigueur et dont tout ce qu'il faut pour publier est là. C'est ce que la suite manipule — la
/// déclaration dont il vient n'a plus d'importance, seule compte la course qu'il modifie.
struct Candidate<'a> {
    /// De quoi le nommer au journal et dans les identifiants publiés : « M12#0 ».
    label: String,
    /// Sa plage supprime-t-elle des arrêts ? Sinon le véhicule passe ailleurs sans rien perdre de sa
    /// desserte : le tronçon publie une modification de tracé seul (cf. [`shape_only`]).
    removes: bool,
    /// Sa modification. Ses périodes : il ne s'applique qu'aux courses qui passent à l'une de ses bornes
    /// pendant l'une d'elles (cf. [`passes_during`]). Sa priorité : sur une course, il cède la place à tout
    /// tronçon plus prioritaire qui s'y applique et en recouvre la plage (cf. [`yield_to_priority`]).
    modification: &'a ResolvedModification,
    segment: &'a DetourSegment,
}

impl<'a> Candidate<'a> {
    fn priority(&self) -> i64 {
        self.modification.record.priority
    }

    fn updated_at(&self) -> i64 {
        self.modification.record.updated_at
    }

    fn direction_id(&self) -> i64 {
        self.modification.record.direction_id
    }

    /// Le tracé d'un tronçon, tel que la recouture le prend.
    fn drawn_path(&self) -> DrawnPath<'a> {
        DrawnPath { points: &self.segment.path, terminus: self.segment.terminus }
    }
}

/// Un tronçon rapporté à une course : ses bornes y ont un rang, et c'est lui qui les ordonne.
#[derive(Clone, Copy)]
struct Applicable<'a> {
    candidate: &'a Candidate<'a>,
    start_index: usize,
    end_index: usize,
}

/// Les courses d'une journée qui reçoivent exactement la même chose : les mêmes modifications, les
/// mêmes déroutements, et le même itinéraire d'origine. Elles sortent en une seule entité.
struct Group<'a> {
    /// Le réseau de la ligne de ces courses : c'est sous lui que l'entité sort (cf. `Networks`).
    network: &'a str,
    modifications: Vec<Modification<'a>>,
    shape_id: &'a Id,
    trip_ids: Vec<&'a Id>,
}

/// Une `Modification` telle qu'elle sera publiée, une fois les chevauchements repliés. Elle vient d'un
/// tronçon, ou de plusieurs qui se recouvraient sur cette course.
struct Modification<'a> {
    parts: Vec<&'a str>,
    start_stop_id: &'a Id,
    /// `None` pour une modification de tracé seul : elle ne remplace aucun arrêt (cf. [`shape_only`]).
    end_stop_id: Option<&'a Id>,
    start_index: usize,
    end_index: usize,
    propagated_delay: i64,
    stops: Vec<(&'a str, i64)>,
    paths: Vec<DrawnPath<'a>>,
    alert_id: Option<&'a str>,
    last_modified_time: i64,
}

/// Ce que les déviations déclarées ajoutent au feed.
#[derive(Default)]
pub struct DetourEntities {
    /// Réseau → ses entités, prêtes à publier.
    pub entities: Map<String, Vec<FeedEntity>>,
    /// Les itinéraires des courses modifiées.
    pub itineraries: DetourItineraries,
}

/// Les entités que les déviations déclarées ajoutent au feed : les arrêts provisoires qu'aucun GTFS ne
/// connaît, les tracés recousus, et les modifications elles-mêmes.
///
/// Elles sortent dans cet ordre — arrêts, tracés, puis modifications qui les référencent. La spec
/// n'impose rien, mais un consommateur qui lit le feed d'une traite y gagne, et ça ne coûte rien.
///
/// Le pivot est LA COURSE, et non la déclaration : la spécification veut qu'une course soit couverte
/// par une seule `TripModifications`, dont le champ `modifications` porte autant de `Modification`
/// qu'il y a de tronçons déviés. Deux infos trafic sur la même ligne et le même sens se retrouvent
/// donc dans la même entité, et une info trafic qui dévie la ligne en deux endroits y met deux
/// modifications. On assemble ce qui s'applique à chaque course, puis on réunit les courses qui
/// reçoivent exactement la même chose.
///
/// Un tronçon qui ne supprime aucun arrêt, lui, produit une `Modification` de TRACÉ SEUL : sa borne
/// amont pour tout sélecteur, ni borne aval ni arrêt de substitution — la spécification le prévoit
/// ainsi, et c'est ce qui porte son délai propagé (cf. `shape_only`). Ce qu'il change — le chemin —
/// passe par le `shape_id` de la course. C'est le cas d'une ligne déviée dans un sens où elle ne perd
/// pas d'arrêt, d'un tracé repris jusqu'au terminus, d'une course rallongée.
///
/// Une entité est émise PAR JOURNÉE DE SERVICE, et non une seule portant plusieurs `service_dates`.
/// Sans cela, les courses de toutes les journées se retrouveraient réunies sous chaque date : une
/// course que son service ne fait rouler que le dimanche serait déclarée modifiée le samedi.
///
/// Le tout est rangé par réseau, celui de la ligne modifiée : le feed ne publie les autres réseaux que
/// sur demande. Chaque réseau emporte ses tracés et les arrêts provisoires que ses modifications
/// désignent — un arrêt provisoire qu'en désignent deux figure donc sous chacun.
///
/// À côté des entités, l'itinéraire que suit chaque course modifiée, jour par jour : le trajet publié
/// et ses arrêts, modifications appliquées. C'est sur lui que le locator situe un véhicule dévié —
/// sans quoi, sorti de l'itinéraire d'origine, il resterait accroché au dernier arrêt d'avant la
/// déviation (cf. `VehicleLocator`). Il reprend exactement ce qui est publié : une course que le
/// feed ne déclare pas modifiée n'en a pas.
pub fn build_detour_entities(
    gtfs: &StaticGtfs,
    modifications: &Map<i64, ResolvedModification>,
    cancel_index: &CancelIndex,
    missed: impl Fn(&str) -> bool,
    provisional: &Map<String, ProvisionalStop>,
    now_seconds: i64,
) -> DetourEntities {
    let mut shapes: Map<String, Shape> = Map::default();
    let mut entities: Vec<(&str, FeedEntity)> = Vec::new();
    // Ce qui a empêché une déclaration de sortir, ou de sortir entière. Un ensemble, et non une liste :
    // les mêmes constats se reposent à l'identique sur des centaines de courses, et le journal n'a
    // besoin de les lire qu'une fois.
    let mut problems: Set<String> = Set::default();

    // Toute course qui part dans les sept jours (cf. `TRIP_MODIFICATIONS_HORIZON`) et n'est pas arrivée à
    // son terminus depuis plus d'une heure (cf. `FINISHED_TRIP_RETENTION`).
    let horizon = now_seconds + TRIP_MODIFICATIONS_HORIZON;
    let retained_since = now_seconds - FINISHED_TRIP_RETENTION;
    let days = service_days_between(gtfs, retained_since, horizon);

    // Les tronçons se jaugent au passage des courses à leurs bornes, qui peut remonter à la veille : la
    // première journée candidate borne donc les périodes à considérer, et non l'instant présent.
    let from = days.first().map_or(retained_since, |day| day.midnight);
    let candidates = collect_candidates(gtfs, modifications, provisional, &mut problems, now_seconds, from, horizon);
    if candidates.is_empty() {
        report(modifications.len(), 0, 0, 0, 0, &problems);
        return DetourEntities::default();
    }

    // Les arrêts provisoires qu'une modification publiée désigne — eux seuls entrent dans le feed —, et
    // les réseaux de ces modifications.
    let mut referenced: Map<&str, Set<&str>> = Map::default();
    // Les tronçons qui ont fini par s'appliquer à au moins une course.
    let mut applied: FxHashSet<&str> = FxHashSet::default();
    // Les tronçons dont au moins une course porte les bornes, en vigueur à son départ ou non.
    let mut served: FxHashSet<&str> = FxHashSet::default();
    // Les tracés recousus, par itinéraire d'origine et combinaison de tronçons.
    let mut spliced_shapes: FxHashMap<String, Option<PublishedShape>> = FxHashMap::default();
    // Les tronçons que porte chaque tracé, par ligne et sens : toutes ses courses ont les mêmes arrêts.
    let mut placed_on_pattern: FxHashMap<(&Id, i64, &Id), Vec<Applicable>> = FxHashMap::default();
    // Les itinéraires des courses modifiées, par trajet publié et suite d'arrêts théorique.
    let mut built_itineraries: FxHashMap<String, Arc<DetourItinerary>> = FxHashMap::default();
    let mut itineraries = DetourItineraries::default();

    let modified_routes: FxHashSet<&Id> = candidates.keys().map(|(route_id, _)| *route_id).collect();

    for day in &days {
        // Les courses du jour qui reçoivent exactement les mêmes modifications et le même itinéraire.
        let mut groups: Map<String, Group> = Map::default();

        for trip_id in day.services.iter().filter_map(|service_id| gtfs.service_trips.get(service_id)).flatten() {
            let Some(meta) = gtfs.trips.get(trip_id).filter(|meta| modified_routes.contains(&meta.route_id)) else {
                continue;
            };
            let Some(applicable) = candidates.get(&(&meta.route_id, meta.direction_id)) else { continue };

            // La course a fini de circuler depuis plus d'une heure, ou part au-delà de l'horizon : la
            // fenêtre glisse, elle la rattrapera.
            let (Some(departure), Some(arrival)) = (gtfs.trip_departures.get(trip_id), gtfs.trip_arrivals.get(trip_id))
            else {
                continue;
            };
            if day.midnight + arrival < retained_since || day.midnight + departure >= horizon {
                continue;
            }

            let (Some(pattern_id), Some(schedule)) =
                (gtfs.trip_patterns.get(trip_id), gtfs.trip_stop_sequences.get(trip_id))
            else {
                continue;
            };
            let placed = placed_on_pattern
                .entry((&meta.route_id, meta.direction_id, pattern_id))
                .or_insert_with(|| match_on_pattern(gtfs, applicable, schedule.stop_ids(), pattern_id));
            if placed.is_empty() {
                continue;
            }

            // Annulée, ou non honorée faute de matériel (cf. `MissedTrips`), la course ne roule pas : elle n'a
            // pas d'itinéraire à modifier.
            if is_cancelled(cancel_index, gtfs, trip_id, day.midnight) || missed(&trip_run(trip_id, &day.date)) {
                continue;
            }

            // Chaque tronçon se jauge au passage de la course à ses bornes, comme les arrêts supprimés des
            // trip updates : la course qui n'atteint la déviation qu'après sa fin ne la prend pas, celle
            // partie avant son début mais qui l'atteint pendant la prend. Une déviation de ce soir se lit
            // dès ce matin, sur les courses de ce soir.
            served.extend(placed.iter().map(|entry| entry.candidate.label.as_str()));
            // Ce n'est qu'entre les tronçons qui valent pour cette course que la priorité départage.
            let arrival_at = |index: usize| schedule.get(index).and_then(|stop| stop.arrival);
            let matched = yield_to_priority(placed.iter().copied().filter(|entry| {
                passes_during(
                    &entry.candidate.modification.periods,
                    day.midnight,
                    [arrival_at(entry.start_index), arrival_at(entry.end_index)],
                    day.midnight + departure,
                )
            }));
            if matched.is_empty() {
                continue;
            }

            // Les deux natures de tronçon se séparent ici. Seuls ceux qui suppriment se replient entre eux ;
            // un tronçon de tracé seul ne remplace rien, et n'a rien à replier.
            let (removing, drawing): (Vec<_>, Vec<_>) = matched.into_iter().partition(|entry| entry.candidate.removes);
            let mut resolved = merge_overlaps(gtfs, removing, schedule, &mut problems);
            let shape_only = shape_only(gtfs, schedule, drawing, &mut resolved, &mut problems);
            resolved.extend(shape_only);
            resolved.sort_by_key(|modification| modification.start_index);
            applied.extend(resolved.iter().flat_map(|modification| modification.parts.iter().copied()));

            let signature = signature_of(&meta.shape_id, &resolved);
            groups
                .entry(signature)
                .or_insert_with(|| Group {
                    network: gtfs.networks.of(&meta.route_id),
                    modifications: resolved,
                    shape_id: &meta.shape_id,
                    trip_ids: Vec::new(),
                })
                .trip_ids
                .push(trip_id);
        }

        for (signature, group) in groups {
            let parts: Vec<String> =
                group.modifications.iter().map(|modification| modification.parts.join("+")).collect();
            let parts = parts.join("-");
            // Les mêmes tronçons ne donnent pas forcément la même chose sur deux branches : des horaires
            // différents les replient différemment. L'empreinte de la signature tranche, et reste la même
            // d'un relevé à l'autre tant que la déclaration ne bouge pas.
            let fingerprint = fingerprint_of(&signature);
            let spliced = spliced_shapes
                .entry(format!("{}|{fingerprint}", group.shape_id))
                .or_insert_with(|| build_shape(gtfs, &mut shapes, &mut problems, &parts, &fingerprint, &group))
                .clone();
            // Sans tracé recousu, la `SelectedTrips` désigne une copie du tracé du GTFS (cf. `copy_shape`).
            let selected_shape_id = match &spliced {
                Some(shape) => Some(shape.shape_id.clone()),
                None => copy_shape(gtfs, &mut shapes, &mut problems, &parts, &group),
            };

            if let Some(original) = gtfs.shapes.get(group.shape_id) {
                let itinerary_shape_id = spliced.as_ref().map_or(&**group.shape_id, |shape| &shape.shape_id);
                let replaced: Vec<ItineraryModification> =
                    group.modifications.iter().map(Modification::on_itinerary).collect();
                for trip_id in &group.trip_ids {
                    let (Some(schedule), Some(departure), Some(arrival), Some(pattern_id)) = (
                        gtfs.trip_stop_sequences.get(trip_id),
                        gtfs.trip_departures.get(*trip_id),
                        gtfs.trip_arrivals.get(*trip_id),
                        gtfs.trip_patterns.get(*trip_id),
                    ) else {
                        continue;
                    };

                    // Les courses d'un groupe partagent leurs modifications et leur trajet, pas toujours leurs
                    // arrêts : deux branches peuvent emprunter le même itinéraire.
                    let itinerary = built_itineraries
                        .entry(format!("{itinerary_shape_id}|{fingerprint}|{pattern_id}"))
                        .or_insert_with(|| {
                            Arc::new(build_itinerary(
                                gtfs,
                                provisional,
                                itinerary_shape_id.to_owned(),
                                original,
                                spliced.as_ref().map(|shape| &shape.splice.shape),
                                schedule,
                                &replaced,
                            ))
                        });
                    itineraries.entry((*trip_id).clone()).or_default().push(DetouredRun {
                        departure: day.midnight + departure,
                        arrival: day.midnight + arrival,
                        itinerary: itinerary.clone(),
                    });
                }
            }

            // Les arrêts du GTFS ne sont jamais republiés : ils y sont déjà, et les redéclarer reviendrait
            // à en proposer une seconde version, avec le risque qu'elle prenne le pas sur la bonne. Ne
            // restent que les arrêts provisoires, publiés parce qu'une modification les désigne — et non
            // parce qu'une déviation les posséderait.
            for (stop_id, _) in group.modifications.iter().flat_map(|modification| &modification.stops) {
                if provisional.contains_key(*stop_id) {
                    referenced.entry(stop_id).or_default().insert(group.network);
                }
            }

            let trip_modifications = TripModifications {
                selected_trips: vec![SelectedTrips {
                    trip_ids: group.trip_ids.iter().map(|trip_id| trip_id.to_string()).collect(),
                    shape_id: selected_shape_id,
                }],
                service_dates: vec![day.date.to_string()],
                // `start_times` ne sert qu'à désigner un départ précis d'une course à fréquence. Les
                // courses sont ici énumérées une à une : une liste non vide ne ferait que restreindre à
                // tort ce qui est déjà désigné sans ambiguïté.
                start_times: Vec::new(),
                modifications: group.modifications.iter().map(Modification::published).collect(),
            };
            entities.push((
                group.network,
                FeedEntity {
                    id: Some(format!("TM:{}:{parts}:{}:{fingerprint}", group.network, day.date)),
                    trip_modifications: Some(trip_modifications.into()),
                    ..Default::default()
                },
            ));
        }
    }

    // Un tronçon dont aucune course ne relève ne laisse rien dans le feed, pas même ses arrêts. C'est le
    // cas à surveiller — des bornes qui ne figurent pas sur l'horaire théorique des courses, parce
    // qu'elles ont été prises sur une autre branche ou que le GTFS a renuméroté ses quais.
    // Un tronçon écrasé partout par un plus prioritaire reste servi : ses bornes, elles, sont bonnes.
    for ((route_id, direction_id), list) in &candidates {
        for candidate in list.iter().filter(|candidate| !served.contains(candidate.label.as_str())) {
            let pattern_ids = &candidate.modification.record.pattern_ids;
            let on_patterns = match pattern_ids.is_empty() {
                true => String::new(),
                false => format!("sur {} ", pattern_ids.join(", ")),
            };
            let then_end = candidate.segment.end_stop_id.as_ref().map(|end| format!(" puis {end}")).unwrap_or_default();
            problems.insert(format!(
                "{} — aucune course de {} sens {direction_id} {on_patterns}ne dessert {}{then_end} dans les sept jours à venir : vérifier les bornes{}.",
                candidate.label,
                line_of(gtfs, route_id),
                candidate.segment.start_stop_id.as_deref().unwrap_or_default(),
                if pattern_ids.is_empty() { "" } else { " et les tracés visés" },
            ));
        }
    }

    report(modifications.len(), applied.len(), referenced.len(), shapes.len(), entities.len(), &problems);

    let mut by_network: Map<String, Vec<FeedEntity>> = Map::default();
    for (network, _) in &entities {
        if by_network.contains_key(*network) {
            continue;
        }
        let stops = referenced.iter().filter(|(_, networks)| networks.contains(network)).map(|(stop_id, _)| {
            let stop = published_stop(&provisional[*stop_id]);
            FeedEntity { id: Some(format!("ST:{stop_id}")), stop: Some(stop.into()), ..Default::default() }
        });
        by_network.insert((*network).to_owned(), stops.collect());
    }
    for (shape_id, shape) in shapes {
        if let Some(list) = by_network.get_mut(gtfs.networks.of(&shape_id)) {
            let id = Some(format!("SH:{shape_id}"));
            list.push(FeedEntity { id, shape: Some(shape.into()), ..Default::default() });
        }
    }
    for (network, entity) in entities {
        by_network[network].push(entity);
    }

    DetourEntities { entities: by_network, itineraries }
}

/// Le nombre de courses qu'un tronçon modifierait avec ces bornes dans les sept jours à venir, par
/// tracé emprunté. L'interface s'en sert pour le dire AVANT l'enregistrement : des
/// bornes que l'horaire théorique ne porte pas ne sélectionnent rien, et le tronçon n'entre alors pas
/// dans le feed. Le détail par tracé dit en plus lesquels desservent ces bornes.
pub fn count_selectable_trips(
    gtfs: &StaticGtfs,
    route_id: &str,
    direction_id: i64,
    bounds: SegmentBounds,
    now_seconds: i64,
) -> Map<Id, usize> {
    let mut counts: Map<Id, usize> = Map::default();
    let mut serves: FxHashMap<&Id, bool> = FxHashMap::default();
    let horizon = now_seconds + TRIP_MODIFICATIONS_HORIZON;
    let retained_since = now_seconds - FINISHED_TRIP_RETENTION;

    for day in service_days_between(gtfs, retained_since, horizon) {
        for trip_id in day.services.iter().filter_map(|service_id| gtfs.service_trips.get(service_id)).flatten() {
            let Some(meta) = gtfs.trips.get(trip_id) else { continue };
            if *meta.route_id != *route_id || meta.direction_id != direction_id {
                continue;
            }

            let (Some(departure), Some(arrival)) = (gtfs.trip_departures.get(trip_id), gtfs.trip_arrivals.get(trip_id))
            else {
                continue;
            };
            if day.midnight + arrival < retained_since || day.midnight + departure >= horizon {
                continue;
            }

            let (Some(pattern_id), Some(schedule)) =
                (gtfs.trip_patterns.get(trip_id), gtfs.trip_stop_sequences.get(trip_id))
            else {
                continue;
            };
            let served = *serves
                .entry(pattern_id)
                .or_insert_with(|| range_on(schedule.stop_ids(), bounds, &gtfs.parent_stations).is_some());
            if served {
                *counts.entry(pattern_id.clone()).or_default() += 1;
            }
        }
    }
    counts
}

/// Les tronçons publiables, indexés par ligne et sens. Tout ce qui empêche un segment de sortir se
/// juge ici, une fois pour toutes : au-delà, on ne raisonne plus que sur des courses.
fn collect_candidates<'a>(
    gtfs: &StaticGtfs,
    modifications: &'a Map<i64, ResolvedModification>,
    provisional: &Map<String, ProvisionalStop>,
    problems: &mut Set<String>,
    now_seconds: i64,
    from: i64,
    horizon: i64,
) -> Map<(&'a Id, i64), Vec<Candidate<'a>>> {
    let mut candidates: Map<(&Id, i64), Vec<Candidate>> = Map::default();
    let window = [AlertPeriod { start: Some(minute_of(from)), end: Some(minute_of(horizon)), daily_window: None }];

    for modification in modifications.values() {
        // Muette — ni activée à la main, ni associée à une info trafic effective (cf. `silent`) —, hors de
        // sa période de communication — de son dernier enregistrement à la fin de sa dernière période —,
        // ou sans période dans les jours à venir, la modification ne s'annonce pas : c'est un choix ou un
        // calendrier, pas un problème, et le journal n'a rien à en dire.
        let communication = modification.communication;
        if modification.silent
            || now_seconds < communication.start
            || communication.end.is_some_and(|end| now_seconds >= end)
            || !periods_overlap(&modification.periods, &window)
        {
            continue;
        }

        let record = &modification.record;
        for (rank, segment) in record.segments.iter().enumerate() {
            let label = format!("M{}#{rank}", record.uid);
            // La borne amont est requise quelle que soit la nature du tronçon : publiée ou non, c'est elle
            // qui désigne les courses concernées. La borne aval peut manquer : la plage court alors
            // jusqu'au bout de chaque course (cf. `range_on`).
            if segment.start_stop_id.is_none() {
                problems.insert(format!("{label} — borne amont du tronçon manquante."));
                continue;
            }

            // La nature du tronçon se lit d'ici : une plage sans arrêt supprimé ne supprime rien, et n'a
            // que son tracé à annoncer.
            let removes = removes_stops(
                gtfs,
                &record.route_id,
                record.direction_id,
                &record.pattern_ids,
                &modification.removed_stop_ids,
                segment.bounds(),
            );
            let drawn = segment.path.len() >= 2;

            if !removes && !drawn {
                problems.insert(format!(
                    "{label} — aucun arrêt supprimé dans sa plage, et pas de tracé : rien à annoncer."
                ));
                continue;
            }

            // Un tronçon peut n'avoir aucun arrêt de substitution : le segment est alors simplement
            // supprimé, et c'est le tracé qui dit par où le véhicule passe à la place. `replacement_stops`
            // admet d'être vide — la spec la veut « de longueur inférieure, égale ou supérieure » aux
            // arrêts remplacés. Il faut seulement qu'il annonce QUELQUE CHOSE : sans arrêt ni tracé, il ne
            // dit rien que les `SKIPPED` des trip updates ne disent déjà.
            if removes && segment.stops.is_empty() && !drawn {
                problems.insert(format!("{label} — ni arrêt de substitution ni tracé : rien à annoncer."));
                continue;
            }

            // Le périmètre a pu changer après coup : des arrêts de substitution saisis quand la plage
            // supprimait encore n'ont plus rien à remplacer. Ils sont laissés de côté, et le journal le
            // dit — les publier reviendrait à ajouter des arrêts à une course qui n'en perd aucun.
            if !removes && !segment.stops.is_empty() {
                problems.insert(format!(
                    "{label} — aucun arrêt supprimé dans sa plage : ses arrêts de substitution sont ignorés, \
                     seuls le tracé et le délai propagé sont publiés."
                ));
            }

            // Un arrêt provisoire disparu de la base ne se rattrape pas : publier la modification laisserait
            // un `stop_id` que rien ne définit, et un consommateur ne saurait qu'en faire.
            let dangling: Vec<&str> = segment
                .stops
                .iter()
                .map(|stop| stop.stop_id.as_str())
                .filter(|stop_id| provisional_stop_uid(stop_id).is_some() && !provisional.contains_key(*stop_id))
                .collect();
            if !dangling.is_empty() {
                problems.insert(format!(
                    "{label} — désigne {}, absent de la base des arrêts provisoires : arrêt à recréer ou à retirer.",
                    dangling.join(", ")
                ));
                continue;
            }

            let list = candidates.entry((&record.route_id, record.direction_id)).or_default();
            list.push(Candidate { label, removes, modification, segment });
        }
    }

    candidates
}

/// Les tronçons que porte ce tracé, dans l'ordre où ses courses les rencontrent.
///
/// Un tronçon n'est retenu que si le tracé porte ses DEUX bornes, dans l'ordre : c'est ce qui écarte
/// les branches et les services partiels qui ne passent pas par le segment dévié, sans avoir à les
/// deviner. Sans borne aval, la course n'a qu'à desservir la borne amont : la plage va jusqu'à son
/// dernier arrêt. S'il nomme des tracés, celui-ci doit en plus en faire partie. Une borne se
/// contente d'un autre quai de sa station (cf. `range_on`).
fn match_on_pattern<'a>(
    gtfs: &StaticGtfs,
    candidates: &'a [Candidate<'a>],
    stop_ids: &[Id],
    pattern_id: &str,
) -> Vec<Applicable<'a>> {
    let matched = candidates
        .iter()
        .filter(|candidate| targets(&candidate.modification.record.pattern_ids, pattern_id))
        .filter_map(|candidate| {
            let range = range_on(stop_ids, candidate.segment.bounds(), &gtfs.parent_stations)?;
            Some(Applicable { candidate, start_index: range.start, end_index: range.end })
        });
    by_position(matched.collect())
}

/// Tranche, sur cette course, entre les tronçons qui s'y appliquent et se recouvrent : le plus
/// prioritaire reste, l'autre s'efface ; à priorité égale, ils restent tous deux, et [`merge_overlaps`]
/// les replie. Seul un tronçon qui reste peut en écraser un autre — comme `resolve_overrides`.
///
/// C'est course par course que cela se juge, et non une fois pour toutes à l'instant de l'indexation :
/// une modification prioritaire le temps d'une manifestation ne vaut que pour les courses qui passent
/// pendant ses périodes. Jugée à l'instant, elle n'écraserait rien tant qu'elle n'a pas commencé — les
/// deux se replieraient alors l'une dans l'autre sur les courses à venir —, puis écraserait l'autre
/// jusque sur les courses d'après sa fin.
fn yield_to_priority<'a>(matched: impl Iterator<Item = Applicable<'a>>) -> Vec<Applicable<'a>> {
    let mut matched: Vec<Applicable> = matched.collect();
    matched.sort_by_key(|entry| Reverse(entry.candidate.priority()));

    let mut kept: Vec<Applicable> = Vec::with_capacity(matched.len());
    for entry in matched {
        let beaten = kept.iter().any(|other| {
            other.candidate.priority() > entry.candidate.priority()
                && other.start_index <= entry.end_index
                && entry.start_index <= other.end_index
        });
        if !beaten {
            kept.push(entry);
        }
    }
    by_position(kept)
}

/// Dans l'ordre où la course les rencontre : c'est celui que [`merge_overlaps`] attend.
fn by_position(mut entries: Vec<Applicable>) -> Vec<Applicable> {
    entries.sort_by_key(|entry| (entry.start_index, entry.end_index));
    entries
}

/// Replie en une seule `Modification` les tronçons qu'une course ne peut pas porter séparément.
///
/// Un `ReplacementStop.travel_time_to_stop` se compte depuis l'ARRÊT DE RÉFÉRENCE de sa modification,
/// celui qui précède immédiatement sa borne amont. Deux tronçons doivent donc fusionner dès que la
/// référence du second tombe dans ce que le premier supprime — ce qui arrive dans deux cas :
///
///  - ils se RECOUVRENT : les mêmes arrêts seraient supprimés deux fois, et la spécification ne dit
///    pas ce qu'un consommateur devrait en faire. C'est une erreur de saisie, et le journal le dit ;
///  - ils se SUIVENT, la borne amont du second venant juste après la borne aval du premier : sa
///    référence est alors le dernier arrêt supprimé par le premier. Publier deux modifications ferait
///    compter les horaires du second depuis un arrêt que la course ne dessert plus — le consommateur
///    retomberait sur la référence du premier, et tout le second tronçon serait décalé d'autant. Rien
///    n'est fautif ici : c'est la seule façon de l'écrire, et il n'y a rien à signaler.
///
/// Dans les deux cas, la modification fusionnée prend les bornes au plus large, met les arrêts de
/// substitution bout à bout, additionne les délais propagés, et REBASE les temps du second sur la
/// référence du premier — la seule qui survive.
fn merge_overlaps<'a>(
    gtfs: &StaticGtfs,
    matched: Vec<Applicable<'a>>,
    schedule: Schedule<'a>,
    problems: &mut Set<String>,
) -> Vec<Modification<'a>> {
    let stop_ids = schedule.stop_ids();
    let mut merged: Vec<Modification> = Vec::new();

    for Applicable { candidate, start_index, end_index } in matched {
        let segment = candidate.segment;
        let path = Some(candidate.drawn_path()).filter(|path| path.points.len() >= 2);

        // La référence du tronçon est l'arrêt qui précède sa borne amont : il faut fusionner dès qu'elle
        // tombe dans ce que le précédent supprime, donc dès `start_index - 1 <= previous.end_index`.
        let previous = match merged.last_mut() {
            Some(previous) if start_index <= previous.end_index + 1 => previous,
            _ => {
                merged.push(Modification {
                    parts: vec![&candidate.label],
                    // Le quai que la course dessert, qui peut n'être pas celui saisi (cf. `range_on`).
                    start_stop_id: &stop_ids[start_index],
                    end_stop_id: Some(&stop_ids[end_index]),
                    start_index,
                    end_index,
                    propagated_delay: segment.propagated_delay,
                    stops: segment.stops.iter().map(|stop| (stop.stop_id.as_str(), stop.travel_time)).collect(),
                    paths: path.into_iter().collect(),
                    alert_id: candidate.modification.alert_id.as_deref(),
                    last_modified_time: candidate.updated_at(),
                });
                continue;
            }
        };

        let offset = rebase_offset(schedule, previous.start_index, start_index);
        let parts = previous.parts.join("+");

        // Le recouvrement, lui, se signale : deux infos trafic qui suppriment les mêmes arrêts décrivent
        // probablement la même perturbation, et leurs délais propagés se comptent alors deux fois.
        if start_index <= previous.end_index {
            problems.insert(format!(
                "{parts} et {} se recouvrent sur {} sens {} : fusionnés en une seule modification. À ressaisir en un seul tronçon.",
                candidate.label,
                line_of(gtfs, &candidate.modification.record.route_id),
                candidate.direction_id(),
            ));
        }
        if offset.is_none() {
            problems.insert(format!(
                "{parts} et {} : horaire théorique incomplet, les temps de parcours du second n'ont pas pu être \
                 rebasés sur la référence du premier.",
                candidate.label
            ));
        }

        previous.parts.push(&candidate.label);
        if end_index > previous.end_index {
            previous.end_index = end_index;
            previous.end_stop_id = Some(&stop_ids[end_index]);
        }
        previous.propagated_delay += segment.propagated_delay;
        previous.last_modified_time = previous.last_modified_time.max(candidate.updated_at());
        previous.paths.extend(path);

        for stop in &segment.stops {
            if !previous.stops.iter().any(|(stop_id, _)| *stop_id == stop.stop_id) {
                previous.stops.push((&stop.stop_id, stop.travel_time + offset.unwrap_or(0)));
            }
        }

        // La spec veut les temps strictement croissants, et le rebasage n'en donne pas la garantie : deux
        // tronçons qui se recouvrent se recouvrent aussi dans le temps. On les écarte d'une seconde plutôt
        // que de publier une suite que le consommateur refuserait.
        for index in 1..previous.stops.len() {
            let before = previous.stops[index - 1].1;
            let time = &mut previous.stops[index].1;
            *time = (*time).max(before + 1);
        }
    }

    merged
}

/// Les `Modification` de tracé seul des tronçons qui ne suppriment rien sur cette course.
///
/// La spécification les prévoit : `start_stop_selector` seul, ni `end_stop_selector` ni
/// `replacement_stops`. Le délai propagé s'applique alors à partir de l'arrêt qui SUIT la borne amont
/// — la borne elle-même est desservie à l'heure. Rien n'est remplacé, et l'arrêt de référence ne sert
/// à rien : il n'y a pas de temps de parcours à compter.
///
/// Une borne amont qu'une modification supprime sur cette course — deux déclarations de même priorité
/// qui se recoupent — ne désignerait qu'un arrêt que la course ne dessert plus. Le tronçon se replie
/// alors dans celle-là, qui emporte son tracé mais pas son délai ; le journal le dit.
fn shape_only<'a>(
    gtfs: &StaticGtfs,
    schedule: Schedule<'a>,
    matched: Vec<Applicable<'a>>,
    removing: &mut [Modification<'a>],
    problems: &mut Set<String>,
) -> Vec<Modification<'a>> {
    let mut published = Vec::new();

    for Applicable { candidate, start_index, .. } in matched {
        let host = removing.iter_mut().find(|other| other.start_index <= start_index && start_index <= other.end_index);
        if let Some(host) = host {
            problems.insert(format!(
                "{} — sa borne amont est supprimée par {} sur {} sens {} : son tracé y est joint, son délai propagé est perdu.",
                candidate.label,
                host.parts.join("+"),
                line_of(gtfs, &candidate.modification.record.route_id),
                candidate.direction_id(),
            ));
            host.parts.push(&candidate.label);
            host.last_modified_time = host.last_modified_time.max(candidate.updated_at());
            host.paths.push(candidate.drawn_path());
            continue;
        }

        published.push(Modification {
            parts: vec![&candidate.label],
            start_stop_id: &schedule.stop_ids()[start_index],
            end_stop_id: None,
            start_index,
            end_index: start_index,
            propagated_delay: candidate.segment.propagated_delay,
            stops: Vec::new(),
            paths: vec![candidate.drawn_path()],
            alert_id: candidate.modification.alert_id.as_deref(),
            last_modified_time: candidate.updated_at(),
        });
    }

    published
}

/// Le temps qui sépare les arrêts de référence de deux tronçons sur cette course — celui qui précède
/// chacune de leurs bornes amont —, d'après l'horaire théorique.
///
/// C'est de quoi décaler les temps de parcours du second pour les rapporter à la référence du premier,
/// et c'est exact : `stop_times.txt` donne l'arrivée à chaque arrêt, il n'y a rien à estimer.
///
/// `None` lorsque l'horaire ne donne pas l'une des deux arrivées — mieux vaut ne rien décaler que
/// décaler n'importe comment, et le journal le dit.
fn rebase_offset(schedule: Schedule, from_start_index: usize, to_start_index: usize) -> Option<i64> {
    // Une borne amont qui ouvre la course n'a pas d'arrêt de référence : c'est elle-même, et les temps se
    // comptent alors depuis son arrivée (cf. `DetourStop::travel_time`).
    let reference = |start_index: usize| schedule.get(start_index.saturating_sub(1))?.arrival;
    Some(reference(to_start_index)? - reference(from_start_index)?)
}

impl Modification<'_> {
    fn on_itinerary(&self) -> ItineraryModification {
        ItineraryModification {
            start_index: self.start_index,
            end_index: self.end_index,
            replaces: self.end_stop_id.is_some(),
            stop_ids: self.stops.iter().map(|(stop_id, _)| Id::from(*stop_id)).collect(),
        }
    }

    fn published(&self) -> PublishedModification {
        let selector = |stop_id: &Id| StopSelector { stop_id: Some(stop_id.to_string()), ..Default::default() };
        let replacement_stops = self.stops.iter().map(|(stop_id, travel_time)| ReplacementStop {
            stop_id: Some((*stop_id).to_owned()),
            travel_time_to_stop: Some(*travel_time as i32),
        });
        PublishedModification {
            // Toujours par identifiant d'arrêt, jamais par rang : une même modification couvre
            // des dizaines de courses dont les `stop_sequence` ne coïncident pas.
            start_stop_selector: Some(selector(self.start_stop_id)),
            // Absent pour une modification de tracé seul : la spec l'interdit quand rien n'est remplacé.
            end_stop_selector: self.end_stop_id.map(selector),
            propagated_modification_delay: Some(self.propagated_delay as i32),
            replacement_stops: replacement_stops.collect(),
            // Facultatif dans la spécification : une modification sans info trafic n'en cite aucune.
            // Celle qu'elle cite est republiée dans le même feed, sous l'identifiant préfixé.
            service_alert_id: self.alert_id.map(republished_alert_id),
            last_modified_time: Some(self.last_modified_time as u64),
        }
    }
}

/// Ce qui distingue ce que reçoit une course de ce que reçoit une autre, pour réunir celles qui reçoivent
/// la même chose sur le même itinéraire.
///
/// Les temps de parcours en font partie, et c'est indispensable depuis qu'une fusion les rebase sur
/// l'horaire théorique : deux courses de la même ligne ne mettent pas le même temps entre les deux
/// arrêts de référence — l'heure de pointe n'est pas le dimanche matin —, et les réunir publierait
/// pour l'une les horaires de l'autre.
///
/// Les identifiants publiés en dérivent (cf. [`fingerprint_of`]) : en changer la forme les change tous.
fn signature_of(shape_id: &str, modifications: &[Modification]) -> String {
    let mut signature = format!("{shape_id}|");
    for (index, modification) in modifications.iter().enumerate() {
        let separator = if index == 0 { "" } else { ";" };
        let _ = write!(
            signature,
            "{separator}{}:{}>{}/{}/",
            modification.parts.join("+"),
            modification.start_stop_id,
            modification.end_stop_id.map_or("null", |stop_id| stop_id),
            modification.propagated_delay,
        );
        for (index, (stop_id, travel_time)) in modification.stops.iter().enumerate() {
            let separator = if index == 0 { "" } else { "," };
            let _ = write!(signature, "{separator}{stop_id}@{travel_time}");
        }
    }
    signature
}

fn fingerprint_of(signature: &str) -> String {
    let digest = Sha1::digest(format!("{TRIP_MODIFICATIONS_ID_SALT}|{signature}"));
    digest[..4].iter().map(|byte| format!("{byte:02x}")).collect()
}

/// Un tracé recousu et publié.
#[derive(Clone)]
struct PublishedShape {
    shape_id: String,
    splice: Arc<Splice>,
}

/// Le tracé dévié correspondant à l'itinéraire d'origine de ces courses, en l'inscrivant au feed au
/// passage. `None` lorsqu'il n'y a rien à publier — aucun tracé dessiné, itinéraire inconnu, ou
/// recouture impossible : la `SelectedTrips` désigne alors une copie du tracé du GTFS (cf.
/// [`copy_shape`]).
fn build_shape(
    gtfs: &StaticGtfs,
    shapes: &mut Map<String, Shape>,
    problems: &mut Set<String>,
    parts: &str,
    fingerprint: &str,
    group: &Group,
) -> Option<PublishedShape> {
    let shape_id = group.shape_id;
    let paths: Vec<DrawnPath> =
        group.modifications.iter().flat_map(|modification| modification.paths.iter().copied()).collect();
    if paths.is_empty() {
        return None;
    }
    if !gtfs.shapes.contains_key(shape_id) {
        problems.insert(format!("{parts} — {shape_id} absent du GTFS, tracé non publié pour ces courses."));
        return None;
    }
    let Some(splice) = gtfs.derived.splices.splice(gtfs, shape_id, fingerprint, &paths) else {
        problems.insert(format!("{parts} — {shape_id} : tracé ou itinéraire réduit à moins de deux points."));
        return None;
    };

    // Les seuls reproches qu'on se permette : un point de divergence loin de l'itinéraire, et un tracé
    // laissé de côté. Le trajet est publié tel quel — il se voit dans l'éditeur, qui en montre le
    // résultat — mais un raccord à plusieurs centaines de mètres vaut d'être signalé.
    for offset in splice.shape.start_offsets.iter().filter(|offset| **offset > MAX_DETOUR_JUNCTION_OFFSET) {
        problems.insert(format!(
            "{parts} — {shape_id} : tracé publié, mais un point de départ est à {} m de l'itinéraire.",
            round(offset * 1000.0)
        ));
    }
    if splice.shape.unreachable > 0 {
        problems.insert(format!(
            "{parts} — {shape_id} : {} tracé(s) laissé(s) de côté, la course ne les atteint pas dans cet ordre, ou deux ouvrent la course.",
            splice.shape.unreachable
        ));
    }

    let shape_id = format!("{}:DEV:{parts}:{}:{fingerprint}", group.network, local_id(shape_id));
    let encoded_polyline = Some(splice.encoded_polyline.clone());
    shapes.insert(shape_id.clone(), Shape { shape_id: Some(shape_id.clone()), encoded_polyline });
    Some(PublishedShape { shape_id, splice })
}

/// Une recouture déjà faite, et les tracés dont elle est issue.
#[derive(Debug)]
struct Splice {
    paths: Vec<(Vec<Coordinates>, Option<DetourTerminus>)>,
    shape: SplicedShape,
    encoded_polyline: String,
}

/// Les recoutures déjà faites sur chaque tracé du GTFS, par combinaison de tronçons. Les entités se
/// rebâtissent à chaque relevé quand les déclarations, elles, ne bougent que de loin en loin. Tout part
/// avec le GTFS qui portait ces tracés.
#[derive(Default)]
pub struct Splices {
    known: Mutex<FxHashMap<Id, FxHashMap<String, Arc<Splice>>>>,
    /// Le tracé du GTFS, encodé une fois pour toutes.
    encoded: Mutex<FxHashMap<Id, String>>,
}

/// Au-delà, les recoutures d'un tracé s'oublient : des déclarations closes les ont laissées là.
const SPLICES_PER_SHAPE: usize = 32;

impl Splices {
    /// La recouture de ces tracés, refaite seulement s'ils ont changé : l'empreinte ne dit rien du dessin.
    fn splice(&self, gtfs: &StaticGtfs, shape_id: &Id, fingerprint: &str, paths: &[DrawnPath]) -> Option<Arc<Splice>> {
        let mut known = self.known.lock().unwrap_or_else(PoisonError::into_inner);
        let known = known.entry(shape_id.clone()).or_default();
        let unchanged = |previous: &&Arc<Splice>| {
            previous.paths.len() == paths.len()
                && previous
                    .paths
                    .iter()
                    .zip(paths)
                    .all(|((points, terminus), path)| points == path.points && *terminus == path.terminus)
        };
        if let Some(previous) = known.get(fingerprint).filter(unchanged) {
            return Some(previous.clone());
        }

        let shape = splice_shape(gtfs.shapes.get(shape_id)?, paths)?;
        let splice = Arc::new(Splice {
            paths: paths.iter().map(|path| (path.points.to_vec(), path.terminus)).collect(),
            encoded_polyline: encode_polyline(shape.shape.points.iter().copied()),
            shape,
        });
        if known.len() >= SPLICES_PER_SHAPE {
            known.clear();
        }
        known.insert(fingerprint.to_owned(), splice.clone());
        Some(splice)
    }
}

/// Le tracé du GTFS de ces courses, recopié dans le feed lorsqu'aucun tracé recousu ne le remplace —
/// aucun tronçon dessiné, ou recouture impossible. La `SelectedTrips` le désigne alors, et le feed se
/// suffit à lui-même : un consommateur trouve dans chaque `TripModifications` le chemin des courses
/// qu'elle sélectionne, sans aller le chercher dans le GTFS.
///
/// La spécification veut un `shape_id` distinct de tous ceux de `shapes.txt` : la copie prend donc un
/// identifiant à elle, « TCAR:GTFS:<tracé> ». Il ne dépend que du tracé d'origine — une même copie sert
/// toutes les modifications et toutes les journées qui en ont besoin, et ne sort qu'une fois.
///
/// `None` lorsque le GTFS ne connaît pas le tracé : il n'y a rien à copier.
fn copy_shape(
    gtfs: &StaticGtfs,
    shapes: &mut Map<String, Shape>,
    problems: &mut Set<String>,
    parts: &str,
    group: &Group,
) -> Option<String> {
    let original_id = group.shape_id;
    let network = group.network;
    let local = original_id.strip_prefix(network).and_then(|rest| rest.strip_prefix(':')).unwrap_or(original_id);
    let shape_id = format!("{network}:GTFS:{local}");
    if shapes.contains_key(&shape_id) {
        return Some(shape_id);
    }

    let Some(original) = gtfs.shapes.get(original_id).filter(|shape| shape.len() >= 2) else {
        // Le même constat que `build_shape`, mot pour mot : le journal ne le lit qu'une fois.
        problems.insert(format!("{parts} — {original_id} absent du GTFS, tracé non publié pour ces courses."));
        return None;
    };

    let mut encoded = gtfs.derived.splices.encoded.lock().unwrap_or_else(PoisonError::into_inner);
    let encoded =
        encoded.entry(original_id.clone()).or_insert_with(|| encode_polyline(original.points.iter().copied())).clone();
    shapes.insert(shape_id.clone(), Shape { shape_id: Some(shape_id.clone()), encoded_polyline: Some(encoded) });
    Some(shape_id)
}

fn report(declared: usize, applied: usize, stops: usize, shapes: usize, modifications: usize, problems: &Set<String>) {
    if declared == 0 {
        return;
    }

    println!("✓ {applied} detour segments published ({stops} stops, {shapes} shapes, {modifications} modifications).");
    for problem in problems {
        eprintln!("\t✘ {problem}");
    }
}

/// Un arrêt provisoire, tel que le GTFS-RT le veut.
fn published_stop(stop: &ProvisionalStop) -> Stop {
    let fields = &stop.fields;
    // Un code ou un quai ne sont d'aucune langue : ils s'en passent.
    let bare = |text: &Option<String>| text.as_deref().map(|text| translated(text, None));
    Stop {
        stop_id: Some(stop.stop_id.clone()),
        stop_code: bare(&fields.stop_code),
        stop_name: Some(translated(&fields.name, Some("fr"))),
        stop_desc: fields.description.as_deref().map(|text| translated(text, Some("fr"))),
        stop_lat: Some(fields.latitude as f32),
        stop_lon: Some(fields.longitude as f32),
        zone_id: fields.zone_id.clone(),
        parent_station: fields.parent_station.clone(),
        wheelchair_boarding: Some(fields.wheelchair_boarding as i32),
        platform_code: bare(&fields.platform_code),
        ..Default::default()
    }
}

fn translated(text: &str, language: Option<&str>) -> TranslatedString {
    let translation = Translation { text: Some(text.to_owned()), language: language.map(str::to_owned) };
    TranslatedString { translation: vec![translation] }
}

/// Le nom commercial de la ligne (« TCAR:07 » → « F7 »), ou à défaut le bout de son identifiant.
fn line_of<'a>(gtfs: &'a StaticGtfs, route_id: &'a str) -> &'a str {
    gtfs.route_names.get(route_id).map_or(local_id(route_id), String::as_str)
}

/// Un instant au format des bornes de période, à la minute : « AAAA-MM-JJTHH:MM ».
fn minute_of(seconds: i64) -> String {
    local(seconds).strftime("%Y-%m-%dT%H:%M").to_string()
}

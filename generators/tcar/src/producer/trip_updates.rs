//! Le relevé des trip updates : ceux des sources, rapportés aux courses qui circulent vraiment, puis les
//! courses qu'elles taisent, reconstruites depuis l'horaire théorique.
use gtfsrt_common::gtfs_rt::{
    FeedMessage, StopScheduleRelationship, StopTimeEvent, StopTimeUpdate, TripScheduleRelationship, TripUpdate,
};
use gtfsrt_disruptions::gtfs_rt::scheduled_trips::scheduled_trip_updates;
use gtfsrt_disruptions::gtfs_rt::service_days::{
    ServiceDay, ServiceRun, resolve_nearest_run, resolve_service_run, service_days, split_run,
};
use gtfsrt_disruptions::gtfs_rt::skipped_stops::{
    CancelIndex, apply_skipped_stops, declare_cancelled, declare_no_realtime, has_skipped_stops, is_cancelled,
};
use gtfsrt_disruptions::gtfs_rt::static_gtfs::{
    StaticGtfs, StopContext, canonical_stop_id, source_stop_id, start_time_of,
};
use gtfsrt_disruptions::network::local_id;
use gtfsrt_disruptions::utils::collections::{Id, Map};
use gtfsrt_disruptions::utils::time::now_seconds;
use rustc_hash::FxHashSet;

use super::run_times::{RunTimes, arrival_time, departure_time, event_time};
use super::{Producer, is_fresh_feed, run_key};
use crate::config::{LEGACY_BACKFILLED_STOPS, LEGACY_TAKEOVER_DELAY, REALTIME_LINES, STOP_TIME_RETENTION};
use crate::gtfs_rt::legacy_relay::{complete_stops, is_legacy_relayed, relayed_run, template_trip};
use crate::gtfs_rt::missed_trips::{MissedReason, MissedTrip, Verdicts, deviates_from_schedule};
use crate::gtfs_rt::stop_time_memory::RememberedStopTime;
use crate::network::HOME_NETWORK;

/// Une course annoncée par une source.
struct SourceTrip {
    network: &'static str,
    id: String,
    trip_update: TripUpdate,
    /// Vient de l'ancien GTFS-RT, déjà rapportée au GTFS publié (cf. `LegacyMatcher::trip_update`).
    legacy: bool,
}

/// Ce qu'un relevé apprend des courses, au fil des sources.
#[derive(Default)]
struct Intake {
    days: Vec<ServiceDay>,
    now: i64,
    // Les courses dont le flux source parle : celles-là n'ont pas à être reconstruites depuis
    // l'horaire théorique, ce qu'il en annonce l'emportant toujours.
    covered: FxHashSet<String>,
    /// Les courses déjà reprises de l'ancien GTFS-RT, pour qu'il ne serve pas deux fois la même.
    legacy_runs: FxHashSet<String>,
    // Les courses que l'ancien GTFS-RT annonce sous leur propre nom. Il annonce parfois en même temps
    // celle d'une autre grille que la plus proche ramène à l'une d'elles : c'est alors l'annonce
    // directe qui fait foi.
    legacy_announced: FxHashSet<String>,
    /// Les courses TCAR à vrai temps réel que publient les sources, et si l'une d'elles y annonce un
    /// écart à l'horaire — la preuve qu'elles roulent (cf. `MissedTrips`).
    present_runs: Map<String, bool>,
    /// Les courses des réseaux relayés qui annoncent un écart à l'horaire : elles roulent, et seul
    /// l'historique des voitures s'en sert — ces réseaux n'ont pas de constat de courses non honorées.
    relayed_deviations: Vec<ServiceRun>,
    /// L'entité sous laquelle chaque course TCAR des sources sort, pour la supprimer après coup.
    home_entity_ids: Map<String, String>,
    /// Réseau → courses que sa source annonce et qui sortent dans le feed.
    source_trips: Map<&'static str, usize>,
    realtime_trips: usize,
    schedule_only: usize,
    cancelled_trips: usize,
    unresolved_trips: usize,
    legacy_trips: usize,
    /// Celles d'une ligne relayée que le GTFS ne fait pas circuler ce jour-là (cf. `LEGACY_RELAYED_LINES`).
    new_trips: usize,
    discarded_legacy_trips: usize,
}

impl Producer {
    // L'ancien GTFS-RT prend le relais du flux SAE, course par course : c'est lui qui alimente le feed
    // quand le SAE est en panne. Faute de l'un comme de l'autre, le relevé précédent est conservé.
    pub fn receive_trip_updates(&mut self, feed: Option<FeedMessage>, legacy_feed: Option<FeedMessage>) {
        if feed.is_some() || legacy_feed.is_some() {
            self.collect_trip_updates(feed, legacy_feed);
        }
        self.stamp_trip_updates();
    }

    fn collect_trip_updates(&mut self, feed: Option<FeedMessage>, legacy_feed: Option<FeedMessage>) {
        let now = now_seconds();
        let gtfs = self.disruptions.gtfs.clone();
        let healthy = is_fresh_feed(feed.as_ref(), now);

        self.trip_updates.clear();
        self.trip_departures.clear();
        self.stop_time_memory.prune(now);
        // Passé le délai de reprise, ce que le SAE a publié d'une course n'empêche plus rien.
        self.source_trip_updated_at.retain(|_, updated_at| now - *updated_at <= LEGACY_TAKEOVER_DELAY);

        // Journées de service auxquelles une course annoncée peut appartenir. Le lendemain en fait partie :
        // une course de « 00:20 » annoncée dix minutes plus tôt relève déjà de la journée suivante, quand
        // le GTFS ne l'écrit pas « 24:20 » sur celle qui s'achève.
        let mut intake = Intake { days: service_days(&gtfs, &[-1, 0, 1]), now, ..Default::default() };

        // Le flux TCAR, puis l'ancien GTFS-RT, puis les réseaux relayés : tous suivent le même chemin, le
        // GTFS les connaissant tous. Seul le tri des lignes sans vrai temps réel est propre à TCAR (cf.
        // `REALTIME_LINES`). L'ancien GTFS-RT passe après le flux SAE, qui l'emporte sur les courses dont
        // tous deux parlent (cf. `covered`) ; ses courses sont rapportées au GTFS publié avant d'entrer
        // (cf. `trip_update`).
        let mut trips: Vec<SourceTrip> = Vec::new();
        for entity in feed.into_iter().flat_map(|feed| feed.entity) {
            let Some(trip_update) = entity.trip_update else { continue };
            // Une ligne relayée ne vient que de l'ancien GTFS-RT.
            if is_legacy_relayed(route_id_of(&trip_update), now) {
                continue;
            }
            let id = entity.id.unwrap_or_default();
            trips.push(SourceTrip { network: HOME_NETWORK, id, trip_update, legacy: false });
        }
        for entity in legacy_feed.into_iter().flat_map(|feed| feed.entity) {
            let converted = entity.trip_update.and_then(|trip_update| {
                let route_id = format!("{HOME_NETWORK}:{}", route_id_of(&trip_update));
                if is_legacy_relayed(&route_id, now) {
                    self.legacy.relayed_trip_update(&route_id, &trip_update)
                } else {
                    self.legacy.trip_update(&trip_update)
                }
            });
            let Some(trip_update) = converted else {
                intake.discarded_legacy_trips += 1;
                continue;
            };
            intake.legacy_announced.extend(trip_id_of(&trip_update).map(str::to_owned));
            let id = entity.id.unwrap_or_default();
            trips.push(SourceTrip { network: HOME_NETWORK, id, trip_update, legacy: true });
        }
        for relayed in self.relayed_networks.trip_updates() {
            for trip_update in relayed.trip_updates {
                let id = trip_id_of(&trip_update).unwrap_or_default().to_owned();
                trips.push(SourceTrip { network: relayed.network, id, trip_update, legacy: false });
            }
        }
        for trip in trips {
            self.receive_trip(trip, &gtfs, &mut intake);
        }

        // Les courses qui ne circulent pas faute de matériel. Le constat ne se fait que sur un flux SAE
        // qui a répondu ce tour-ci, frais et non vide : faute de quoi toutes passeraient pour absentes. Le
        // départ et l'arrivée sont ceux qu'annoncent les trip updates tout juste relevés, à défaut les
        // théoriques : une course qui part en retard n'est pas orpheline à l'heure.
        let verdicts = SourceVerdicts {
            times: RunTimes {
                gtfs: &gtfs,
                trip_updates: &self.trip_updates,
                departures: &self.trip_departures,
                days: &intake.days,
            },
            cancel_index: &self.disruptions.modification_index.cancel_index,
            now,
        };
        let evaluation = self.missed_trips.evaluate(&gtfs, &verdicts, healthy, now);
        for trip in &evaluation.detected {
            println!("\t➔ {}", describe_missed_trip(&gtfs, trip));
        }

        // Celles que les sources publient encore sortent supprimées sous leur propre entité ; les absentes
        // le sont parmi les courses reconstruites depuis l'horaire théorique.
        for (run, entity_id) in &intake.home_entity_ids {
            if self.is_missed(run, now)
                && let Some(trip_update) = self.trip_updates.get_mut(entity_id)
            {
                declare_cancelled(trip_update);
            }
        }

        // L'historique des voitures suit : la journée planifiée — un GTFS rechargé la réécrit —, les courses
        // qui annoncent un écart à l'horaire, celles qui manquent, celles qu'une modification annule.
        self.history.plan(&gtfs, self.disruptions.gtfs_imported_at(), now);
        let deviating = intake.present_runs.iter().filter(|(_, deviates)| **deviates).map(|(run, _)| {
            let (trip_id, date) = split_run(run);
            ServiceRun { trip_id: trip_id.into(), date: date.into() }
        });
        let rolling: Vec<ServiceRun> = deviating.chain(std::mem::take(&mut intake.relayed_deviations)).collect();
        self.history.observe_realtime(&gtfs, &rolling, now);
        // Une course supprimée d'avance n'a pas encore manqué : l'historique ne l'apprend qu'orpheline.
        let mut missed = self.missed_trips.list();
        missed.retain(|listed| listed.trip.reason != MissedReason::Anticipated);
        self.history.record_misses(&gtfs, &missed);
        let cancel_index = &self.disruptions.modification_index.cancel_index;
        self.history
            .record_cancellations(|trip_id, midnight| is_cancelled(cancel_index, &gtfs, trip_id, midnight), now);

        // Toutes les autres courses des vingt-quatre heures à venir qui n'ont pas fini de circuler : le
        // flux source les ignore, l'horaire théorique les connaît (cf. `scheduled_trip_updates`).
        let scheduled = scheduled_trip_updates(
            &gtfs,
            &self.disruptions.modification_index.skip_index,
            cancel_index,
            &intake.covered,
            |run| self.is_missed(run, now),
            now,
        );
        let rebuilt = scheduled.len();
        self.trip_updates.extend(scheduled);

        let paused = match evaluation {
            _ if evaluation.paused => ", missed-trip detection paused",
            _ if evaluation.orphans_paused => ", missed-trip detection paused (no vehicle updated)",
            _ => "",
        };
        self.report_trip_updates(&intake, rebuilt, paused);
        self.rebuild_detour_entities();
    }

    /// Retient ce qu'une source dit d'une course.
    fn receive_trip(&mut self, trip: SourceTrip, gtfs: &StaticGtfs, intake: &mut Intake) {
        let SourceTrip { network, id, mut trip_update, legacy } = trip;
        let now = intake.now;
        let announced_id: Option<Id> = trip_id_of(&trip_update).map(Id::from);

        // La course qui circule vraiment, et la journée de service dont elle relève — deux choses que le
        // flux dit mal. Il ne nomme pas la journée, quand les journées de service se chevauchent : après
        // minuit, celle d'hier est encore ouverte. Et il se trompe d'exemplaire de la course, le GTFS en
        // décrivant un par service qui l'assure. On tranche les deux sur l'horaire annoncé, et à défaut
        // d'horaire sur l'instant du relevé : le flux ne parle que de courses en train de rouler ou sur
        // le point de partir.
        //
        // Le `start_date` que le producteur déclare parfois lui-même n'est plus retenu : une source qui
        // se trompe de version de la course se trompe de journée par la même occasion.
        //
        // L'ancien GTFS-RT, lui, se trompe de grille, comme pour les positions : il annonce le dimanche des
        // courses du samedi. On se rabat alors sur la plus proche qui circule (cf. `resolve_nearest_run`).
        //
        // Sur une ligne relayée, la course annoncée est publiée elle-même (cf. `LEGACY_RELAYED_LINES`).
        let reference = announced_time(&trip_update).unwrap_or(now);
        let relayed = (legacy && is_legacy_relayed(route_id_of(&trip_update), now))
            .then(|| relayed_run(gtfs, &intake.days, announced_id.as_deref()?, reference))
            .flatten();
        let is_new = relayed.as_ref().is_some_and(|relayed| !relayed.scheduled);
        let as_is = relayed.is_some();
        let run = relayed.map(|relayed| relayed.run).or_else(|| {
            let trip_id = announced_id.as_deref()?;
            let resolve = if legacy { resolve_nearest_run } else { resolve_service_run };
            resolve(gtfs, &intake.days, trip_id, reference)
        });
        let key = run.as_ref().map(run_key);

        // Faute de course qui circule, celle de l'ancien GTFS-RT est écartée : à la différence du flux SAE,
        // ce qu'il annonce hors de toute journée de service est faux, pas en avance sur le GTFS. Celle que
        // le flux SAE a déjà servie n'a pas à l'être une seconde fois, ni celle qu'il annonce lui-même
        // sous son propre nom (cf. `legacy_announced`).
        //
        // Une course que le flux SAE publie lui reste tant qu'il l'a mise à jour depuis moins de
        // `LEGACY_TAKEOVER_DELAY` : l'ancien GTFS-RT ne la reprend qu'au-delà, et remplace alors ce
        // que le SAE en dit encore, sous le même identifiant d'entité.
        if legacy {
            let taken = |key: &String, run: &ServiceRun| {
                self.source_trip_updated_at.get(key).is_some_and(|at| now - at <= LEGACY_TAKEOVER_DELAY)
                    || intake.legacy_runs.contains(key)
                    || (announced_id.as_ref() != Some(&run.trip_id) && intake.legacy_announced.contains(&*run.trip_id))
            };
            let Some((key, run)) = key.as_ref().zip(run.as_ref()).filter(|(key, run)| !taken(key, run)) else {
                intake.discarded_legacy_trips += 1;
                return;
            };
            if let Some(announced_id) = announced_id.as_ref().filter(|announced_id| **announced_id != run.trip_id) {
                rebase_stops(gtfs, &mut trip_update, announced_id, &run.trip_id);
            }
            intake.legacy_runs.insert(key.clone());
            intake.legacy_trips += 1;
            intake.new_trips += usize::from(is_new);
        }

        if let (Some(announced_id), None) = (&announced_id, &run) {
            intake.unresolved_trips += 1;
            eprintln!(
                "\t✘ {announced_id} — aucune version rattachable à une journée de service, relayée telle quelle."
            );
        }

        // Faute de rattachement, la course est relayée comme la source l'annonce : l'horaire théorique
        // peut être en retard sur le service en cours, et l'écarter ferait disparaître du feed une course
        // qui roule bel et bien.
        let trip_id: Option<Id> = run.as_ref().map(|run| run.trip_id.clone()).or(announced_id);
        let meta = trip_id.as_ref().and_then(|trip_id| gtfs.trips.get(trip_id));
        let schedule = trip_id.as_ref().and_then(|trip_id| gtfs.trip_stop_sequences.get(trip_id));

        if let Some(trip) = &mut trip_update.trip {
            let relationship = if is_new { TripScheduleRelationship::New } else { TripScheduleRelationship::Scheduled };
            trip.schedule_relationship = Some(relationship as i32);
            trip.trip_id = trip_id.as_ref().map(Id::to_string);
            let start_time = trip_id.as_ref().and_then(|trip_id| start_time_of(gtfs, trip_id));
            trip.start_time = start_time.or(trip.start_time.take());
            trip.start_date = run.as_ref().map(|run| run.date.to_string());
            // Le flux ne renseigne jamais le sens : sans le GTFS statique, toute course passerait pour un
            // aller et les suppressions déclarées au retour ne s'appliqueraient à rien.
            // Une course relayée que le GTFS ne connaît pas garde celui que l'ancien GTFS-RT lui donne.
            let announced = trip.direction_id.filter(|_| as_is).unwrap_or(0);
            trip.direction_id = Some(meta.map_or(announced, |meta| meta.direction_id as u32));
        }

        let route_id = trip_update.trip.as_ref().and_then(|trip| trip.route_id.clone()).unwrap_or_default();
        let direction_id = trip_update.trip.as_ref().and_then(|trip| trip.direction_id).map(i64::from);
        for stop in &mut trip_update.stop_time_update {
            stop.schedule_relationship = Some(StopScheduleRelationship::Scheduled as i32);
            // Un arrêt fusionné dans un autre, éclaté en un quai par ligne et par sens, ou remplacé course par
            // course par le quai où elle part vraiment, n'est plus celui que le GTFS donne à la course : sous
            // son ancien identifiant, il ne se rapprocherait d'aucun quai de l'horaire théorique — ni les
            // suppressions d'arrêt ni le consommateur du feed ne sauraient le situer.
            if let Some(stop_id) = stop.stop_id.as_mut().filter(|stop_id| !stop_id.is_empty()) {
                let context = StopContext {
                    route_id: Some(meta.map_or(route_id.as_str(), |meta| &meta.route_id)),
                    direction_id,
                    trip_id: trip_id.as_deref(),
                    stop_sequence: stop.stop_sequence.map(i64::from),
                };
                *stop_id = canonical_stop_id(gtfs, stop_id, context);
            }
        }

        let home = network == HOME_NETWORK;
        let realtime =
            !home || as_is || has_source_realtime(gtfs, local_id(&route_id), trip_id.as_deref().unwrap_or(""));

        // Le départ annoncé pour la course, avant que les suppressions d'arrêt ne remanient l'horaire.
        // Les lignes sans vrai temps réel n'y ont pas droit : la source y rebadge l'horaire théorique,
        // son « départ » n'en dirait pas plus que le GTFS statique.
        if let Some(key) = key.as_ref().filter(|_| realtime)
            && let Some(departure) = announced_departure(
                &trip_update,
                schedule.and_then(|schedule| schedule.first()).map(|stop| stop.stop_sequence),
            )
        {
            self.trip_departures.insert(key.clone(), departure);
        }

        let midnight =
            run.as_ref().and_then(|run| intake.days.iter().find(|day| day.date == run.date)).map(|day| day.midnight);
        let updated_at =
            trip_update.timestamp.filter(|timestamp| *timestamp != 0).map_or(now, |timestamp| timestamp as i64);
        if let (Some(run), Some(key), Some(midnight)) = (&run, &key, midnight) {
            // Ce que la course dit d'elle-même, avant que les arrêts rendus ne la complètent : un écart à
            // l'horaire théorique prouve qu'elle roule, son absence la laisse suspecte (cf. `MissedTrips`).
            let deviates = deviates_from_schedule(&trip_update, schedule, midnight);
            if !home {
                if deviates {
                    intake.relayed_deviations.push(run.clone());
                }
            } else if realtime {
                *intake.present_runs.entry(key.clone()).or_default() |= deviates;

                // Les arrêts que la source a déjà quittés, mais dont l'heure théorique n'est pas encore venue :
                // une course en avance les retire de ses horaires, et le voyageur qui s'y présente à l'heure
                // retomberait sur le théorique, quand le véhicule est passé. On les lui rend avec ce qu'elle en
                // annonçait en dernier, d'où la mémoire tenue d'abord (cf. `backfill_stops`). Après le départ
                // annoncé, qu'un horaire rendu au terminus ne doit pas fausser.
                //
                // Une course que le SAE a cessé de mettre à jour n'apprend rien à la mémoire : ses horaires
                // sont des prévisions périmées, qui écraseraient à chaque relevé ce que l'ancien GTFS-RT,
                // passé après lui, a annoncé de plus frais (cf. `LEGACY_TAKEOVER_DELAY`).
                if legacy || now - updated_at <= LEGACY_TAKEOVER_DELAY {
                    self.remember_stop_times(key, &trip_update, &run.trip_id, midnight);
                }
                if as_is {
                    self.complete_relayed_trip(key, &mut trip_update, &run.trip_id, midnight);
                } else {
                    let nearby = if legacy { LEGACY_BACKFILLED_STOPS } else { 0 };
                    self.backfill_stops(key, &mut trip_update, &run.trip_id, midnight, now, nearby);
                }
            }
        }

        if let Some(key) = &key {
            intake.covered.insert(key.clone());
            // La mise à jour est datée par le SAE lui-même : une course qu'il continue de publier sans plus la
            // rafraîchir vieillit comme une course qu'il a lâchée. Faute de date, c'est celle du relevé ; une
            // date à venir ne compte que pour maintenant.
            if home && !legacy {
                self.source_trip_updated_at.insert(key.clone(), updated_at.min(now));
            }
        }

        // L'identifiant est celui de la course retenue, et non celui qu'annonce l'entité : la course a pu
        // être réappariée, et il désignerait alors l'exemplaire d'une autre journée. C'est le moule des
        // courses reconstruites depuis le théorique, pour que les deux ne puissent pas se dédoubler.
        //
        // Il porte la journée de service pour la même raison qu'elles : deux occurrences d'une même
        // course peuvent circuler ensemble — celle d'hier qui s'achève après minuit et celle
        // d'aujourd'hui qui part à « 25:10 » — et sous un identifiant nu, la seconde écraserait la
        // première.
        let mut entity_id = format!("ET:{network}:{}", local_id(trip_id.as_deref().unwrap_or(&id)));
        if let Some(run) = &run {
            entity_id = format!("{entity_id}:{}", run.date);
        }
        if let Some(key) = key.as_ref().filter(|_| home) {
            intake.home_entity_ids.insert(key.clone(), entity_id.clone());
        }

        // Annulée par une modification : ce que la source en dit ne tient plus, temps réel compris.
        if let (Some(trip_id), Some(midnight)) = (&trip_id, midnight)
            && is_cancelled(&self.disruptions.modification_index.cancel_index, gtfs, trip_id, midnight)
        {
            declare_cancelled(&mut trip_update);
            self.trip_updates.insert(entity_id, trip_update);
            *intake.source_trips.entry(network).or_default() += 1;
            intake.cancelled_trips += 1;
            return;
        }

        // Les suppressions se jaugent au passage de la course aux bornes de chaque tronçon dévié ;
        // faute de connaître sa journée de service, à son départ, et faute de celui-ci, à l'instant du
        // relevé.
        let departure = trip_id.as_ref().and_then(|trip_id| gtfs.trip_departures.get(trip_id));
        let departs_at = midnight.zip(departure).map_or(now, |(midnight, departure)| midnight + departure);
        let skip_index = &self.disruptions.modification_index.skip_index;
        apply_skipped_stops(&mut trip_update, &route_id, skip_index, gtfs, midnight, departs_at);

        // Ligne sans vrai temps réel : on ne relaie pas ses horaires, seulement l'existence de la course
        // et ses suppressions d'arrêt — la forme même que prennent les courses reconstruites.
        if realtime {
            intake.realtime_trips += 1;
        } else {
            // Ni temps réel ni suppression : la course se réduirait au NO_DATA de son premier arrêt, qui
            // n'apprend rien de plus que l'horaire théorique. Sauf supprimée à la main : elle sort alors
            // supprimée (cf. `home_entity_ids`), le théorique ne la reconstruisant pas — la source la couvre.
            let cancelled = key.as_ref().is_some_and(|key| self.is_missed(key, now));
            if !has_skipped_stops(&trip_update) && !cancelled {
                return;
            }
            declare_no_realtime(&mut trip_update, schedule);
            intake.schedule_only += 1;
        }

        self.trip_updates.insert(entity_id, trip_update);
        *intake.source_trips.entry(network).or_default() += 1;
    }

    /// Retient l'horaire que la source annonce pour chaque arrêt de la course (cf. `StopTimeMemory`),
    /// jusqu'à `STOP_TIME_RETENTION` après la fin de la course — théorique ou annoncée, la plus
    /// tardive des deux : ses arrêts desservis se publient tant qu'elle circule. Un arrêt sans horaire
    /// n'apprend rien : il n'est pas retenu.
    fn remember_stop_times(&mut self, run: &str, trip_update: &TripUpdate, trip_id: &str, midnight: i64) {
        let filled = |event: &Option<StopTimeEvent>| event_time(event).filter(|time| *time != 0);
        let mut announced: Vec<(i64, RememberedStopTime)> = trip_update
            .stop_time_update
            .iter()
            .filter_map(|stop| {
                let (arrival, departure) = (filled(&stop.arrival), filled(&stop.departure));
                arrival.or(departure)?;
                let stop_id = stop.stop_id.as_deref().filter(|stop_id| !stop_id.is_empty())?.into();
                let remembered = RememberedStopTime { stop_id, arrival, departure, keep_until: 0 };
                Some((stop.stop_sequence.unwrap_or(0).into(), remembered))
            })
            .collect();

        let schedule = self.disruptions.gtfs.trip_stop_sequences.get(trip_id);
        let scheduled = schedule.into_iter().flat_map(|schedule| schedule.iter()).filter_map(|stop| stop.arrival);
        let passages = announced.iter().filter_map(|(_, stop)| stop.arrival.max(stop.departure));
        let end = scheduled.map(|arrival| midnight + arrival).chain(passages).max().unwrap_or(midnight);
        for (_, stop) in &mut announced {
            stop.keep_until = end + STOP_TIME_RETENTION;
        }
        self.stop_time_memory.remember(run.to_owned(), announced);
    }

    /// Rend à la course les arrêts qui précèdent le premier qu'annonce la source. Tous ceux dont on a
    /// retenu un horaire (`recall`) sont rendus avec lui : l'estimation faite juste avant le passage, qui
    /// date le passage du véhicule à chacun des arrêts qu'il a desservis.
    ///
    /// Faute d'en avoir jamais reçu — premier relevé de la course, ou arrêt que la source a sauté —, il
    /// n'est rendu, avec le retard ou l'avance du premier arrêt annoncé, que s'il en a besoin :
    ///
    ///  - son heure théorique n'est pas encore venue. Une course en avance l'a déjà desservi et la source
    ///    n'en parle plus ; sans lui, le voyageur qui s'y présente à l'heure se verrait promettre le
    ///    passage théorique d'un véhicule déjà reparti. Son horaire, désormais passé, dit au contraire
    ///    qu'il l'est ;
    ///  - il est l'un des `nearby` qui précèdent immédiatement. L'ancien GTFS-RT passe à l'arrêt suivant
    ///    dès que le véhicule arrive au sien : celui où il se trouve encore, portes ouvertes, n'aurait
    ///    sinon plus d'horaire (cf. `LEGACY_BACKFILLED_STOPS`).
    ///
    /// Ce retard se déduit de l'horaire annoncé et de l'horaire théorique du GTFS publié, posé sur la
    /// journée de service de la course (`midnight`). Le champ `delay` de la source ne s'y prête pas : il
    /// manque parfois, et l'ancien GTFS-RT le compte sur une autre base que ce GTFS. Pour la même raison,
    /// les arrêts rendus n'en portent pas — seulement l'horaire.
    fn backfill_stops(
        &self,
        run: &str,
        trip_update: &mut TripUpdate,
        trip_id: &str,
        midnight: i64,
        now: i64,
        nearby: usize,
    ) {
        let Some(schedule) = self.disruptions.gtfs.trip_stop_sequences.get(trip_id) else { return };
        let Some(first) = trip_update.stop_time_update.first() else { return };
        let Some(index) =
            schedule.iter().position(|stop| Some(stop.stop_sequence) == first.stop_sequence.map(i64::from))
        else {
            return;
        };

        let scheduled = schedule.get(index).and_then(|stop| stop.arrival);
        let delay = arrival_time(first).zip(scheduled).map(|(announced, scheduled)| announced - (midnight + scheduled));

        let stops = schedule.iter().take(index).enumerate();
        let mut backfilled: Vec<StopTimeUpdate> = stops
            .filter_map(|(rank, stop)| {
                let remembered = self.stop_time_memory.recall(run, stop.stop_sequence);
                let (arrival, departure) = match remembered.filter(|remembered| remembered.stop_id == *stop.stop_id) {
                    Some(known) => (known.arrival.or(known.departure), known.departure.or(known.arrival)),
                    None => {
                        let scheduled = midnight + stop.arrival?;
                        let time = Some(scheduled + delay?);
                        if rank + nearby < index && scheduled < now {
                            return None;
                        }
                        (time, time)
                    }
                };
                let event = |time| Some(StopTimeEvent { time, ..Default::default() });
                Some(StopTimeUpdate {
                    stop_sequence: Some(stop.stop_sequence as u32),
                    stop_id: Some(stop.stop_id.to_string()),
                    arrival: event(arrival),
                    departure: event(departure),
                    ..Default::default()
                })
            })
            .collect();
        backfilled.append(&mut trip_update.stop_time_update);
        trip_update.stop_time_update = backfilled;
    }

    /// Rend à une course relayée tous les arrêts de son parcours (cf. `complete_stops`) : l'ancien GTFS-RT
    /// tait ceux qu'elle a desservis, et souvent les derniers. Celle que le GTFS ne décrit pas prend pour
    /// modèle une course de sa ligne et de son sens (cf. `template_trip`), dont elle adopte les rangs.
    fn complete_relayed_trip(&self, run: &str, trip_update: &mut TripUpdate, trip_id: &str, midnight: i64) {
        let gtfs = &*self.disruptions.gtfs;
        let mut template_id = trip_id;
        if gtfs.trip_stop_sequences.get(trip_id).is_none() {
            let direction_id = trip_update.trip.as_ref().and_then(|trip| trip.direction_id).unwrap_or(0);
            let around = announced_time(trip_update).map(|time| time - midnight);
            let template = template_trip(gtfs, route_id_of(trip_update), direction_id.into(), around);
            let Some(template) = template else { return };
            template_id = template;
            rebase_stops(gtfs, trip_update, trip_id, template_id);
        }
        let Some(template) = gtfs.trip_stop_sequences.get(template_id) else { return };
        let announced = std::mem::take(&mut trip_update.stop_time_update);
        trip_update.stop_time_update = complete_stops(announced, template, |stop| {
            let known = self.stop_time_memory.recall(run, stop.stop_sequence)?;
            if known.stop_id != *stop.stop_id {
                return None;
            }
            Some((known.arrival.or(known.departure)?, known.departure.or(known.arrival)?))
        });
    }

    fn report_trip_updates(&self, intake: &Intake, rebuilt: usize, paused: &str) {
        let missed = self.missed_trips.counts(&self.disruptions.gtfs, intake.now);
        let sources: Vec<String> =
            intake.source_trips.iter().map(|(network, count)| format!("{count} {network}")).collect();
        let some = |count: usize, before: &str, after: &str| match count {
            0 => String::new(),
            count => format!("{before}{count} {after}"),
        };
        println!(
            "✓ {} trip updates ({} from sources; {} realtime, {} source without realtime, {} source cancelled, {rebuilt} rebuilt from schedule, {} departures announced, {} unresolved trips, {} relayed from the legacy feed ({} new), {} legacy trips discarded, {} missed ({} in progress{}{}){}{}{paused}).",
            self.trip_updates.len(),
            sources.join(", "),
            intake.realtime_trips,
            intake.schedule_only,
            intake.cancelled_trips,
            self.trip_departures.len(),
            intake.unresolved_trips,
            intake.legacy_trips,
            intake.new_trips,
            intake.discarded_legacy_trips,
            missed.cancelled,
            missed.ongoing,
            some(missed.upcoming, ", ", "upcoming"),
            some(missed.anticipated, ", ", "anticipated"),
            some(missed.restored, " + ", "restored"),
            some(missed.suspended, " + ", "suspended"),
        );
    }
}

/// Ce que les flux tout juste relevés disent des courses qu'on soupçonne de manquer. Le départ et l'arrivée
/// sont ceux qu'annoncent les trip updates, à défaut les théoriques : une course qui part en retard n'est pas
/// orpheline à l'heure.
struct SourceVerdicts<'a> {
    times: RunTimes<'a>,
    cancel_index: &'a CancelIndex,
    now: i64,
}

impl Verdicts for SourceVerdicts<'_> {
    fn departs_at(&self, run: &ServiceRun) -> Option<i64> {
        self.times.departure(run)
    }

    fn arrives_at(&self, run: &ServiceRun) -> Option<i64> {
        self.times.arrival(run)
    }

    fn judged(&self, trip_id: &str, midnight: i64) -> bool {
        let gtfs = self.times.gtfs;
        let line_id = gtfs.trips.get(trip_id).map_or("", |meta| local_id(&meta.route_id));
        has_source_realtime(gtfs, line_id, trip_id) && !is_cancelled(self.cancel_index, gtfs, trip_id, midnight)
    }

    // Une course sous-traitée à TNI n'est jamais jugée, et un constat déjà fait sur elle tombe. De même sur
    // une ligne relayée : son véhicule y roule sous la course d'un autre jour, et la sienne passerait à tort
    // pour orpheline, les suivantes de sa voiture avec elle.
    fn exempt(&self, trip_id: &str, _midnight: i64) -> bool {
        let gtfs = self.times.gtfs;
        is_tni_block(gtfs, trip_id)
            || gtfs.trips.get(trip_id).is_some_and(|meta| is_legacy_relayed(&meta.route_id, self.now))
    }
}

/// La source a-t-elle un vrai temps réel pour cette course TCAR ? Il faut que sa ligne en ait un (cf.
/// `REALTIME_LINES`), et que la course ne soit pas sous-traitée à TNI (cf. `is_tni_block`) : ses bus ne
/// sont pas dans le SAE TCAR. Une course que le GTFS statique ne connaît pas suit sa ligne.
pub(super) fn has_source_realtime(gtfs: &StaticGtfs, line_id: &str, trip_id: &str) -> bool {
    REALTIME_LINES.contains(&line_id) && !is_tni_block(gtfs, trip_id)
}

/// La course est-elle portée par une voiture TNI — `block_id` « TNI:06-1 » —, c'est-à-dire sous-traitée ?
/// Ses bus ne sont pas dans le temps réel TCAR, et ne le seront pas : ils relèveront de celui de TNI, le
/// jour où il existera. La course n'a donc ni véhicule publié depuis le SAE, ni trip update au-delà de
/// ses suppressions d'arrêt (cf. `has_source_realtime`), et n'est jamais constatée non honorée.
fn is_tni_block(gtfs: &StaticGtfs, trip_id: &str) -> bool {
    gtfs.trips.get(trip_id).is_some_and(|meta| meta.block_id.starts_with("TNI:"))
}

fn route_id_of(trip_update: &TripUpdate) -> &str {
    trip_update.trip.as_ref().and_then(|trip| trip.route_id.as_deref()).unwrap_or("")
}

fn trip_id_of(trip_update: &TripUpdate) -> Option<&str> {
    trip_update.trip.as_ref()?.trip_id.as_deref().filter(|trip_id| !trip_id.is_empty())
}

/// Le premier horaire que le flux annonce pour cette course, en secondes epoch, ou `None` s'il
/// n'en annonce aucun. N'importe lequel de ses arrêts fait l'affaire pour la rapporter à sa journée de
/// service : tous tombent dans le même créneau de quelques dizaines de minutes, et les journées
/// candidates sont distantes de vingt-quatre heures.
fn announced_time(trip_update: &TripUpdate) -> Option<i64> {
    trip_update.stop_time_update.iter().filter_map(departure_time).find(|time| *time > 0)
}

/// Le départ annoncé pour cette course, en secondes epoch, ou `None` lorsque le flux n'en parle
/// pas : une course déjà partie perd ses premiers arrêts, et l'horaire du suivant ne dit pas quand
/// elle a démarré. C'est sans conséquence — un véhicule en course n'attend plus rien.
fn announced_departure(trip_update: &TripUpdate, origin: Option<i64>) -> Option<i64> {
    let first = trip_update.stop_time_update.first()?;
    // Le rang du premier arrêt selon l'horaire théorique, et à défaut celui que le GTFS impose.
    if first.stop_sequence.map(i64::from) == Some(origin.unwrap_or(1)) { departure_time(first) } else { None }
}

/// Reporte les arrêts d'un trip update sur une autre course, d'après leur quai : la course retenue à
/// la place de celle qu'annonçait la source (cf. `resolve_nearest_run`) part et arrive aux mêmes quais,
/// mais ne dessert pas forcément les mêmes entre les deux, ni au même rang. Un arrêt qu'elle ne
/// dessert pas est écarté. Les quais se cherchent dans l'ordre, pour qu'une ligne qui repasse par le
/// même ne le confonde pas avec son second passage.
///
/// Deux quais que le GTFS attribue course par course à la place d'un même arrêt (cf.
/// `StaticGtfs.platform_stops`) se valent : l'arrêt prend alors le quai de la course retenue.
fn rebase_stops(gtfs: &StaticGtfs, trip_update: &mut TripUpdate, from_trip_id: &str, trip_id: &str) {
    let Some(schedule) = gtfs.trip_stop_sequences.get(trip_id) else {
        trip_update.stop_time_update.clear();
        return;
    };
    let mut from = 0;
    trip_update.stop_time_update.retain_mut(|update| {
        let Some(stop_id) = update.stop_id.as_deref().filter(|stop_id| !stop_id.is_empty()) else { return false };
        let cited = source_stop_id(gtfs, stop_id, from_trip_id, update.stop_sequence.map(i64::from));
        let matched = schedule
            .iter()
            .enumerate()
            .skip(from)
            .find(|(_, stop)| source_stop_id(gtfs, stop.stop_id, trip_id, Some(stop.stop_sequence)) == cited);
        let Some((index, stop)) = matched else { return false };
        from = index + 1;
        update.stop_sequence = Some(stop.stop_sequence as u32);
        update.stop_id = Some(stop.stop_id.to_string());
        true
    });
}

/// Une course non honorée, telle qu'elle s'écrit au journal.
fn describe_missed_trip(gtfs: &StaticGtfs, trip: &MissedTrip) -> String {
    let trip_id = &trip.trip_id;
    let meta = gtfs.trips.get(trip_id);
    let clock = match gtfs.trip_departures.get(trip_id) {
        None => "?".to_owned(),
        Some(departure) => format!("{:02}:{:02}", departure / 3600, departure % 3600 / 60),
    };
    let line = meta.map_or("?", |meta| gtfs.route_names.get(&meta.route_id).map_or(&*meta.route_id, String::as_str));
    let headsign = meta.map_or("?", |meta| &*meta.headsign);
    let why = match trip.reason {
        MissedReason::Manual => "supprimée à la main",
        MissedReason::Anticipated => "voiture non honorée sur une course précédente",
        MissedReason::Orphan => "sans véhicule rattaché",
    };
    format!("{trip_id} ({line} {clock} → {headsign}) non honorée : {why}.")
}

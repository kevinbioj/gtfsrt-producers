//! Le GTFS statique du réseau : son modèle, sa lecture, et les index qui rapprochent les références du SAE.

use std::{
    collections::{HashMap, HashSet},
    io::{Read, Seek},
    sync::Arc,
};

use anyhow::{Result, ensure};
use gtfsrt_common::gtfs::{Archive, Interner, Service, Services, parse_time};
use jiff::civil::Date;
use unicode_normalization::UnicodeNormalization;

/// Un quai du réseau : son libellé et la station qui le porte.
struct Stop {
    name: Box<str>,
    parent_station: Box<str>,
}

/// Une course du GTFS : sa ligne, son sens, sa destination, son service et son horaire théorique.
pub struct Trip {
    pub id: Box<str>,
    pub route_id: Arc<str>,
    pub direction_id: u32,
    pub headsign: Arc<str>,
    service: Option<Arc<Service>>,
    /// L'horaire théorique, relatif à `base` : les courses d'une même ligne n'en ont que quelques-uns, à leur heure de
    /// départ près.
    schedule: Arc<[RelativeStop]>,
    /// En secondes depuis le minuit de la journée de service.
    base: i32,
    /// La course que le véhicule enchaîne, dans le même bloc.
    next: Option<u32>,
}

/// Un arrêt dans un horaire théorique, compté depuis le départ de la course.
#[derive(Clone, PartialEq, Eq, Hash)]
struct RelativeStop {
    stop_id: Arc<str>,
    sequence: u32,
    /// [`NO_TIME`] lorsque le GTFS n'écrit pas d'horaire.
    arrival: i32,
    departure: i32,
}

const NO_TIME: i32 = i32::MIN;

/// Un arrêt dans l'horaire théorique d'une course. Les horaires sont en secondes depuis le minuit de la journée de
/// service, donc au-delà de 86 400 pour une course qui déborde sur le lendemain (« 25:10:00 »).
pub struct TripStop {
    pub sequence: u32,
    pub stop_id: Arc<str>,
    pub arrival: Option<i64>,
    pub departure: Option<i64>,
}

impl Trip {
    /// Départ du premier arrêt, en secondes depuis le minuit de la journée de service.
    pub fn departure(&self) -> Option<i64> {
        self.time(self.schedule.first()?.departure)
    }

    /// Arrivée au dernier arrêt, dans la même unité que [`Self::departure`].
    pub fn arrival(&self) -> Option<i64> {
        self.time(self.schedule.last()?.arrival)
    }

    /// Horaire théorique, ordonné par rang.
    pub fn stops(&self) -> Vec<TripStop> {
        self.schedule.iter().map(|stop| self.stop(stop)).collect()
    }

    pub fn first_stop(&self) -> Option<TripStop> {
        Some(self.stop(self.schedule.first()?))
    }

    pub fn last_stop(&self) -> Option<TripStop> {
        Some(self.stop(self.schedule.last()?))
    }

    pub fn serves(&self, stop_id: &str) -> bool {
        self.schedule.iter().any(|stop| &*stop.stop_id == stop_id)
    }

    pub fn operates_on(&self, date: Date) -> bool {
        self.service.as_ref().is_some_and(|service| service.operates_on(date))
    }

    fn stop(&self, stop: &RelativeStop) -> TripStop {
        TripStop {
            sequence: stop.sequence,
            stop_id: stop.stop_id.clone(),
            arrival: self.time(stop.arrival),
            departure: self.time(stop.departure),
        }
    }

    fn time(&self, relative: i32) -> Option<i64> {
        (relative != NO_TIME).then(|| i64::from(self.base) + i64::from(relative))
    }
}

#[derive(Default)]
pub struct Gtfs {
    /// Les quais. Les stations elles-mêmes n'y figurent pas.
    stops: HashMap<Arc<str>, Stop>,
    /// Identifiant de quai en MAJUSCULES → identifiant réel. Le SAE écrit ses références en capitales (« HECC11 »)
    /// quand le GTFS les écrit en minuscules (« hecc11 ») : le rapprochement ignore donc la casse.
    stop_id_by_ref: HashMap<String, Arc<str>>,
    routes: HashSet<Arc<str>>,
    /// Nom commercial en MAJUSCULES → identifiant. Chez Twisto les deux coïncident, mais rien ne l'impose.
    route_id_by_short_name: HashMap<String, Arc<str>>,
    /// Triées par identifiant.
    trips: Box<[Trip]>,
    /// Indices des courses, triés par ligne et départ. C'est par là que se retrouve une course dont le SAE ne donne pas
    /// l'identifiant GTFS.
    departures: Box<[u32]>,
}

/// Un quai tel que le SAE l'annonce, à rapprocher d'un quai du GTFS.
pub struct AnnouncedStop<'a> {
    /// Son identifiant GTFS, s'il en a un.
    pub stop_id: Option<&'a str>,
    pub stop_ref: &'a str,
    pub name: &'a str,
}

impl Gtfs {
    pub fn is_empty(&self) -> bool {
        self.trips.is_empty()
    }

    pub fn trip(&self, id: &str) -> Option<&Trip> {
        let index = self.trips.binary_search_by(|trip| (*trip.id).cmp(id)).ok()?;
        Some(&self.trips[index])
    }

    pub fn has_stop(&self, id: &str) -> bool {
        self.stops.contains_key(id)
    }

    /// L'identifiant GTFS du quai que désigne une référence SAE, ou `None` lorsque le GTFS l'ignore : il arrive qu'il
    /// ait un arrêt de retard sur le terrain.
    pub fn resolve_stop_id(&self, stop_ref: &str) -> Option<&Arc<str>> {
        match self.stops.get_key_value(stop_ref) {
            Some((id, _)) => Some(id),
            None => self.stop_id_by_ref.get(&stop_ref.to_uppercase()),
        }
    }

    /// L'identifiant GTFS de la ligne que nomme le SAE, ou `None` pour une ligne qu'il ne connaît pas.
    pub fn resolve_route_id(&self, line: &str) -> Option<&Arc<str>> {
        self.routes.get(line).or_else(|| self.route_id_by_short_name.get(&line.to_uppercase()))
    }

    /// Les courses d'une ligne partant à cette heure, quel que soit leur arrêt d'origine.
    pub fn trips_departing(&self, route_id: &str, departure: i64) -> impl Iterator<Item = &Trip> {
        let key = |index: u32| departure_key(&self.trips[index as usize]);
        let start = self.departures.partition_point(|&index| key(index) < (route_id, Some(departure)));
        let trips = self.departures[start..].iter().map(|&index| &self.trips[index as usize]);
        trips.take_while(move |trip| departure_key(trip) == (route_id, Some(departure)))
    }

    /// Les courses que le véhicule enchaîne après celle-ci, dans le même bloc.
    pub fn following_trips<'a>(&'a self, trip: &'a Trip) -> impl Iterator<Item = &'a Trip> {
        std::iter::successors(Some(trip), |trip| Some(&self.trips[trip.next? as usize])).skip(1)
    }

    /// Deux quais sont-ils le même point d'arrêt ? Le SAE et le GTFS ne numérotent pas toujours les quais d'un même
    /// arrêt de la même façon (« NOKA12 » pour « noka11 »), et c'est leur station parente qui les réunit.
    ///
    /// Le quai annoncé étant parfois inconnu du GTFS, deux recours prennent le relais :
    ///
    ///  - le **code d'arrêt** que porte la référence, une fois son numéro de quai retiré : « BAMA02 » et « bama01 » sont
    ///    les deux quais de « Bas Manoir », dont le GTFS ne décrit que le second. C'est le recours qui porte, la source
    ///    ne publiant pas toujours le libellé de ses arrêts ;
    ///  - le **libellé**, quand elle le donne, sans considération de casse ni d'accents ; l'un peut préciser l'autre
    ///    (« Buron » pour « Buron (anc. Arromanches) »).
    ///
    /// Une quinzaine de codes désignent bien deux arrêts distincts (« jufe01 » Jules Ferry et « jufe02 » Jean Effel) :
    /// c'est à l'appelant de n'interroger que le quai que la course dessert au rang annoncé.
    pub fn same_station(&self, announced: AnnouncedStop, stop_id: &str) -> bool {
        let Some(other) = self.stops.get(stop_id) else { return false };

        if let Some(announced_id) = announced.stop_id {
            return announced_id == stop_id
                || self.stops.get(announced_id).is_some_and(|stop| {
                    !stop.parent_station.is_empty() && stop.parent_station == other.parent_station
                });
        }

        let code = stop_code(announced.stop_ref);
        if code.len() >= MIN_STOP_CODE_LENGTH && code == stop_code(stop_id) {
            return true;
        }

        let name = normalize_name(announced.name);
        let reference = normalize_name(&other.name);
        !name.is_empty() && !reference.is_empty() && (name.starts_with(&reference) || reference.starts_with(&name))
    }
}

fn departure_key(trip: &Trip) -> (&str, Option<i64>) {
    (&trip.route_id, trip.departure())
}

/// Longueur en deçà de laquelle un code d'arrêt ne distingue plus rien.
const MIN_STOP_CODE_LENGTH: usize = 3;

/// Le réseau écrit ses quais « code + numéro » (« bama01 ») : le numéro retiré, ce qui reste nomme l'arrêt.
fn stop_code(stop_ref: &str) -> String {
    stop_ref.to_lowercase().trim_end_matches(|char: char| char.is_ascii_digit()).to_owned()
}

/// Un libellé d'arrêt réduit à ses lettres et ses chiffres, pour être comparé d'une source à l'autre.
fn normalize_name(name: &str) -> String {
    name.nfd().flat_map(char::to_lowercase).filter(char::is_ascii_alphanumeric).collect()
}

// --- Lecture de l'archive

impl Gtfs {
    /// Lit l'archive. `shapes.txt` est ignoré : la source situe elle-même ses véhicules sur leur course (quai, rang et
    /// distance restante), et ce fichier pèse à lui seul treize mégaoctets.
    pub fn import(mut archive: Archive<impl Read + Seek>) -> Result<Self> {
        let mut gtfs = Self::default();
        let mut ids = Interner::default();

        gtfs.read_stops(&mut archive, &mut ids)?;
        gtfs.read_routes(&mut archive, &mut ids)?;
        gtfs.read_trips(&mut archive, &mut ids)?;
        ensure!(!gtfs.is_empty(), "no trip in trips.txt");

        println!(
            "✓ Loaded {} stops, {} routes, {} trips from GTFS.",
            gtfs.stops.len(),
            gtfs.routes.len(),
            gtfs.trips.len()
        );
        Ok(gtfs)
    }

    /// Les quais du réseau. Les stations sont écartées : le SAE ne désigne jamais qu'un quai.
    fn read_stops(&mut self, archive: &mut Archive<impl Read + Seek>, ids: &mut Interner) -> Result<()> {
        let optional = ["location_type", "parent_station"];
        archive.read("stops.txt", ["stop_id", "stop_name"], optional, |[id, name], [location_type, parent_station]| {
            if !id.is_empty() && matches!(location_type, None | Some("" | "0")) {
                let id = ids.intern(id);
                self.stop_id_by_ref.insert(id.to_uppercase(), id.clone());
                let parent_station = parent_station.unwrap_or_default().into();
                self.stops.insert(id, Stop { name: name.into(), parent_station });
            }
            Ok(())
        })
    }

    fn read_routes(&mut self, archive: &mut Archive<impl Read + Seek>, ids: &mut Interner) -> Result<()> {
        archive.read_optional("routes.txt", ["route_id"], ["route_short_name"], |[id], [short_name]| {
            if !id.is_empty() {
                let id = ids.intern(id);
                if let Some(short_name) = short_name.filter(|name| !name.is_empty()) {
                    self.route_id_by_short_name.insert(short_name.to_uppercase(), id.clone());
                }
                self.routes.insert(id);
            }
            Ok(())
        })?;
        Ok(())
    }

    /// Les courses et leurs horaires théoriques, avec les index qui en dépendent.
    fn read_trips(&mut self, archive: &mut Archive<impl Read + Seek>, ids: &mut Interner) -> Result<()> {
        let services = Services::import(archive, |_| true)?;
        let unscheduled: Arc<[RelativeStop]> = Arc::default();

        let mut trips = Vec::new();
        let optional = ["service_id", "trip_headsign", "direction_id", "block_id"];
        archive.read(
            "trips.txt",
            ["trip_id", "route_id"],
            optional,
            |[id, route_id], [service_id, headsign, direction_id, block_id]| {
                if id.is_empty() || route_id.is_empty() {
                    return Ok(());
                }
                let service_id = service_id.unwrap_or_default();
                let trip = Trip {
                    id: id.into(),
                    route_id: ids.intern(route_id),
                    direction_id: direction_id.and_then(|id| id.trim().parse().ok()).unwrap_or(0),
                    headsign: ids.intern(headsign.unwrap_or_default()),
                    service: services.get(service_id).cloned(),
                    schedule: unscheduled.clone(),
                    base: 0,
                    next: None,
                };
                // Le service y entre : un même `block_id` sert parfois à deux services dont les courses n'ont rien à
                // voir entre elles.
                let block_id = block_id.map(str::trim).filter(|id| !id.is_empty());
                let block = block_id.map(|block_id| (ids.intern(service_id), ids.intern(block_id)));
                trips.push((trip, block));
                Ok(())
            },
        )?;
        trips.sort_by(|(a, _), (b, _)| a.id.cmp(&b.id));
        // Déclarée deux fois, une course vaut par sa dernière déclaration
        trips.reverse();
        trips.dedup_by(|(a, _), (b, _)| a.id == b.id);
        trips.reverse();
        let (trips, trip_blocks): (Vec<_>, Vec<_>) = trips.into_iter().unzip();
        self.trips = trips.into();

        let timed_trips = self.read_stop_times(archive, ids)?;
        self.link_blocks(&timed_trips, &trip_blocks);

        // À égalité de tout, la première course dont les horaires apparaissent l'emporte
        let mut departures = timed_trips;
        departures.retain(|&index| self.trips[index as usize].departure().is_some());
        departures
            .sort_by(|&a, &b| departure_key(&self.trips[a as usize]).cmp(&departure_key(&self.trips[b as usize])));
        self.departures = departures.into();
        Ok(())
    }

    /// Lit les horaires théoriques. Renvoie les courses dans l'ordre où ils apparaissent.
    fn read_stop_times(&mut self, archive: &mut Archive<impl Read + Seek>, ids: &mut Interner) -> Result<Vec<u32>> {
        let mut timed_trips = Vec::new();
        let mut schedules = HashSet::new();
        // Les arrêts d'une course se suivent d'ordinaire : son horaire est mis en commun dès qu'une autre commence, de
        // sorte que le fichier n'est jamais tenu tout entier. Sinon, il est repris là où il en était.
        let mut current: Option<usize> = None;
        let mut stops: Vec<TripStop> = Vec::new();

        let required = ["trip_id", "stop_id", "stop_sequence"];
        let optional = ["arrival_time", "departure_time"];
        archive.read("stop_times.txt", required, optional, |[trip_id, stop_id, sequence], [arrival, departure]| {
            if current.is_none_or(|index| *self.trips[index].id != *trip_id) {
                if let Some(index) = current.take() {
                    self.trips[index].set_stops(&mut stops, &mut schedules);
                }
                let Ok(index) = self.trips.binary_search_by(|trip| (*trip.id).cmp(trip_id)) else { return Ok(()) };
                stops = self.trips[index].stops();
                current = Some(index);
            }
            let (Some(index), Ok(sequence)) = (current, sequence.trim().parse()) else { return Ok(()) };
            if stop_id.is_empty() {
                return Ok(());
            }

            if stops.is_empty() {
                timed_trips.push(index as u32);
            }
            // Un arrêt sans horaire déclaré prend celui de l'autre événement : le GTFS autorise à n'en écrire qu'un, et
            // une course dont le premier arrêt n'aurait pas d'heure serait introuvable.
            let time = |time: Option<&str>| parse_time(time?).ok().map(i64::from);
            let (arrival, departure) = (time(arrival), time(departure));
            stops.push(TripStop {
                sequence,
                stop_id: ids.intern(stop_id),
                arrival: arrival.or(departure),
                departure: departure.or(arrival),
            });
            Ok(())
        })?;
        if let Some(index) = current {
            self.trips[index].set_stops(&mut stops, &mut schedules);
        }
        Ok(timed_trips)
    }

    /// Chaîne les courses qu'un même véhicule enchaîne, dans l'ordre de leurs départs théoriques.
    fn link_blocks(&mut self, timed_trips: &[u32], trip_blocks: &[Option<(Arc<str>, Arc<str>)>]) {
        let mut blocks: HashMap<_, Vec<u32>> = HashMap::new();
        for &index in timed_trips {
            if let Some(block) = &trip_blocks[index as usize]
                && self.trips[index as usize].departure().is_some()
            {
                blocks.entry(block).or_default().push(index);
            }
        }
        for mut block in blocks.into_values() {
            block.sort_by_key(|&index| self.trips[index as usize].departure());
            for pair in block.windows(2) {
                self.trips[pair[0] as usize].next = Some(pair[1]);
            }
        }
    }
}

impl Trip {
    /// Vide `stops`, qui n'est pas tenu d'être ordonné.
    fn set_stops(&mut self, stops: &mut Vec<TripStop>, schedules: &mut HashSet<Arc<[RelativeStop]>>) {
        stops.sort_by_key(|stop| stop.sequence);
        let base = stops.first().and_then(|stop| stop.departure).unwrap_or(0);
        let relative = |time: Option<i64>| time.map_or(NO_TIME, |time| (time - base) as i32);
        let schedule: Vec<_> = stops
            .drain(..)
            .map(|stop| RelativeStop {
                arrival: relative(stop.arrival),
                departure: relative(stop.departure),
                sequence: stop.sequence,
                stop_id: stop.stop_id,
            })
            .collect();

        self.base = base as i32;
        self.schedule = match schedules.get(&*schedule) {
            Some(known) => known.clone(),
            None => {
                let schedule: Arc<[RelativeStop]> = schedule.into();
                schedules.insert(schedule.clone());
                schedule
            }
        };
    }
}

/// Un horaire en secondes depuis minuit tel que le GTFS l'écrit (« 25:10:00 »).
pub fn format_service_time(seconds: i64) -> String {
    let seconds = seconds.max(0);
    format!("{:02}:{:02}:{:02}", seconds / 3600, seconds % 3600 / 60, seconds % 60)
}

#[cfg(test)]
pub mod tests {
    use gtfsrt_common::gtfs::testing::archive;
    use jiff::civil::date;

    use super::*;

    /// Les minuits de décembre 2026 à Paris tombent à 23 h UTC la veille : celui du mardi 22.
    pub const MIDNIGHT: i64 = 1_797_894_000;

    fn import(files: &[(&str, &str)]) -> Result<Gtfs> {
        Gtfs::import(archive(files))
    }

    const FILES: [(&str, &str); 6] = [
        (
            "stops.txt",
            "\u{feff}stop_id,stop_name,location_type,parent_station\n\
             aaaa01,\"Arrêt A\",0,PA\naaaa02,Arrêt A,0,PA\nbbbb01,Buron (anc. Arromanches),,PB\n\
             cccc01,C,0,PC\ndddd01,D,0,PD\nxxxx01,X,0,PX\nPA,Arrêt A,1,\n",
        ),
        ("routes.txt", "route_id,route_short_name\n5,5\nNVCV,Nav\n"),
        (
            "trips.txt",
            "trip_id,route_id,service_id,trip_headsign,direction_id,block_id\n\
             T1,5,S,Terminus D,0,B1\nT2,5,S,Terminus A,1,B1\nT3,5,S,Terminus D,0,B1\nT4,5,W,Terminus D,0,B1\n",
        ),
        (
            "calendar.txt",
            "service_id,monday,tuesday,wednesday,thursday,friday,saturday,sunday,start_date,end_date\n\
             S,1,1,1,1,1,0,0,20261201,20261231\nW,0,0,0,0,0,1,1,20261201,20261231\n",
        ),
        ("calendar_dates.txt", "service_id,date,exception_type\nS,20261225,2\nW,20261225,1\n"),
        // T1 : 8 h 00 → 8 h 30 ; T2 repart cinq minutes plus tard du même arrêt ; T3 part d'un autre arrêt que T2.
        (
            "stop_times.txt",
            "trip_id,stop_id,stop_sequence,arrival_time,departure_time\n\
             T1,bbbb01,2,08:10:00,08:10:00\nT1,aaaa01,1,08:00:00,08:00:00\nT1,cccc01,3,08:20:00,\nT1,dddd01,4,08:30:00,08:30:00\n\
             T2,dddd01,1,08:35:00,08:35:00\nT2,aaaa02,2,09:05:00,09:05:00\n\
             T3,bbbb01,1,09:10:00,09:10:00\nT3,dddd01,2,25:10:00,25:10:00\n\
             T4,aaaa01,1,08:00:00,08:00:00\nT4,dddd01,2,08:30:00,08:30:00\n",
        ),
    ];

    pub fn gtfs() -> Gtfs {
        import(&FILES).unwrap()
    }

    #[test]
    fn reads_trips_in_stop_order() {
        let gtfs = gtfs();
        let trip = gtfs.trip("T1").unwrap();
        assert_eq!(
            trip.stops().iter().map(|stop| &*stop.stop_id).collect::<Vec<_>>(),
            ["aaaa01", "bbbb01", "cccc01", "dddd01"]
        );
        assert_eq!((trip.departure(), trip.arrival()), (Some(8 * 3600), Some(8 * 3600 + 1800)));
        assert_eq!(trip.stops()[2].departure, Some(8 * 3600 + 1200)); // reprise de l'arrivée
        assert_eq!(gtfs.trip("T3").unwrap().arrival(), Some(25 * 3600 + 600));
    }

    #[test]
    fn missing_mandatory_file_is_an_error() {
        let files: Vec<_> = FILES.into_iter().filter(|(name, _)| *name != "stop_times.txt").collect();
        assert!(import(&files).is_err());
    }

    #[test]
    fn reads_archives_whose_files_are_in_a_folder() {
        let paths = FILES.map(|(name, content)| (format!("gtfs-TWISTO du 18122026/{name}"), content));
        let files: Vec<_> = paths.iter().map(|(path, content)| (path.as_str(), *content)).collect();
        assert!(import(&files).unwrap().trip("T1").is_some());
    }

    #[test]
    fn blocks_do_not_mix_services() {
        let gtfs = gtfs();
        let following = |id| {
            let trips = gtfs.following_trips(gtfs.trip(id).unwrap());
            trips.map(|trip| trip.id.to_string()).collect::<Vec<_>>()
        };
        assert_eq!(following("T1"), ["T2", "T3"]);
        assert!(following("T3").is_empty());
        assert!(following("T4").is_empty());
    }

    #[test]
    fn services_follow_calendar_and_exceptions() {
        let gtfs = gtfs();
        // T1 relève du service S, T4 du service W.
        let operating = |date| ["T1", "T4"].map(|id| gtfs.trip(id).unwrap().operates_on(date));
        assert_eq!(operating(date(2026, 12, 22)), [true, false]);
        assert_eq!(operating(date(2026, 12, 25)), [false, true]);
        assert_eq!(operating(date(2027, 1, 5)), [false, false]);
    }

    #[test]
    fn resolves_references_whatever_their_case() {
        let gtfs = gtfs();
        assert_eq!(gtfs.resolve_stop_id("AAAA01").map(|id| &**id), Some("aaaa01"));
        assert_eq!(gtfs.resolve_stop_id("PA"), None); // une station
        assert_eq!(gtfs.resolve_stop_id(""), None);
        assert_eq!(gtfs.resolve_route_id("NAV").map(|id| &**id), Some("NVCV"));
    }

    #[test]
    fn recognizes_the_same_station() {
        let gtfs = gtfs();
        let known = |id, other| gtfs.same_station(AnnouncedStop { stop_id: Some(id), stop_ref: "", name: "" }, other);
        assert!(known("aaaa01", "aaaa02"));
        assert!(!known("aaaa01", "bbbb01"));

        let unknown = |stop_ref, name| gtfs.same_station(AnnouncedStop { stop_id: None, stop_ref, name }, "bbbb01");
        assert!(unknown("BBBB07", ""));
        assert!(unknown("ZZZZ01", "BÛRON"));
        assert!(!unknown("ZZZZ01", ""));
        assert!(!unknown("01", "Autre"));
    }

    #[test]
    fn schedules_are_shared_and_interleaved_rows_gathered() {
        let mut files = FILES;
        files[2].1 = "trip_id,route_id,service_id\nA,5,S\nB,5,S\n";
        files[5].1 = "trip_id,stop_id,stop_sequence,arrival_time,departure_time\n\
                      A,aaaa01,1,08:00:00,08:00:00\nB,aaaa01,1,09:00:00,09:00:00\n\
                      A,bbbb01,2,08:05:00,08:05:00\nB,bbbb01,2,09:05:00,09:05:00\n";
        let gtfs = import(&files).unwrap();
        let (a, b) = (gtfs.trip("A").unwrap(), gtfs.trip("B").unwrap());
        assert!(Arc::ptr_eq(&a.schedule, &b.schedule));
        assert_eq!((a.arrival(), b.arrival()), (Some(8 * 3600 + 300), Some(9 * 3600 + 300)));
        assert_eq!(gtfs.trips_departing("5", 9 * 3600).map(|trip| &*trip.id).collect::<Vec<_>>(), ["B"]);
    }

    #[test]
    fn service_times_exceed_a_day() {
        assert_eq!(format_service_time(90_600), "25:10:00");
        assert_eq!(format_service_time(-5), "00:00:00");
    }
}

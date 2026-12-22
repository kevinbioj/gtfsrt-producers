use std::any::Any;
use std::io::BufRead;
use std::sync::{Arc, LazyLock, OnceLock};

use anyhow::{Result, bail};
use regex::Regex;
use rustc_hash::FxHashMap;
use serde::Serialize;
use sha1::{Digest, Sha1};

use super::gtfs_files::{CsvScanner, GtfsArchive, StopTimes, hash_of, read_stop_times};
use super::stop_names::{normalize_stop_name, stop_name_key};
use super::trip_schedules::{StopLayout, TripSchedules};
use crate::network::Networks;
use crate::utils::collections::{Id, Map, Set};
use crate::utils::geometry::{Coordinates, Polyline, project_on_shape};
use crate::utils::memoize::Memo;

#[derive(Clone, Debug, PartialEq, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct RouteDirection {
    pub direction_id: i64,
    pub headsigns: Vec<String>,
}

/// Un arrêt dans l'itinéraire d'une ligne : son quai (stopId) et son nom normalisé.
#[derive(Clone, Debug)]
pub struct OrderedStop {
    pub stop_id: Id,
    pub name: Arc<str>,
}

/// Un tracé emprunté : les courses d'une ligne et d'un sens qui desservent exactement la même suite
/// de quais. C'est ce qui départage deux services d'un même sens qui ne passent pas au même endroit —
/// la 305 vers l'Hôtel de Ville ou vers le Lycée Flaubert.
///
/// Il s'identifie par sa suite de quais, et non par son `shape_id` : sur le GTFS du réseau les deux se
/// correspondent un pour un, mais la shape est une empreinte de géométrie qu'une régénération du GTFS
/// peut renouveler sans qu'aucun arrêt ne bouge.
#[derive(Clone, Debug)]
pub struct RoutePattern {
    /// Empreinte de la suite de quais (cf. `pattern_id_of`).
    pub pattern_id: Id,
    /// La shape de ses courses — celle de la première rencontrée, s'il devait y en avoir plusieurs.
    pub shape_id: Id,
    pub stops: Arc<[OrderedStop]>,
    /// Nombre de courses du GTFS qui l'empruntent, tous services confondus.
    pub trip_count: usize,
}

/// Ce que le GTFS statique dit d'une course : sa ligne, son sens, sa destination affichée, son tracé,
/// et le service qui décide des jours où elle circule.
#[derive(Clone, Debug)]
pub struct TripMeta {
    pub route_id: Id,
    pub direction_id: i64,
    pub headsign: Id,
    pub shape_id: Id,
    pub service_id: Id,
    /// La voiture qui la porte (« TCAR:01-03 »), telle que `block_id` la nomme ; vide sans elle.
    pub block_id: Id,
}

/// Le calendrier hebdomadaire d'un service : les jours qu'il dessert et l'enveloppe de dates où cela
/// vaut. Les exceptions datées de `calendar_dates.txt` s'y ajoutent ou s'en retranchent ensuite (cf.
/// `StaticGtfs.calendar_exceptions`).
#[derive(Clone, Debug)]
pub struct ServiceCalendar {
    /// Jours desservis, du lundi (indice 0) au dimanche (indice 6), dans l'ordre des colonnes du GTFS.
    pub weekdays: [bool; 7],
    /// Bornes INCLUSES de validité, au format `AAAAMMJJ` du GTFS. Vides si le fichier ne les déclare pas.
    pub start_date: String,
    pub end_date: String,
}

/// Journée ajoutée par une exception de `calendar_dates.txt`.
pub const SERVICE_ADDED: i64 = 1;
/// Journée retirée par une exception de `calendar_dates.txt`.
pub const SERVICE_REMOVED: i64 = 2;

/// Sens → itinéraires ordonnés des arrêts.
pub type DirectionSequences = Map<i64, Vec<Arc<[OrderedStop]>>>;

#[derive(Default)]
pub struct StaticGtfs {
    /// Comment ses identifiants disent leur réseau.
    pub networks: Networks,
    /// Nom d'arrêt normalisé → identifiants des quais (enfants) portant ce nom.
    pub stop_name_index: Map<Arc<str>, Set<Id>>,
    /// Clé tolérante (`stop_name_key`) → noms normalisés qui la produisent (clés de `stop_name_index`).
    pub stop_key_index: Map<String, Set<Arc<str>>>,
    /// routeId → directions desservies avec leurs terminus (headsigns).
    pub route_directions: Map<Id, Vec<RouteDirection>>,
    /// routeId → directionId → itinéraires ordonnés des arrêts (pour étendre les plages « de X à Y »).
    /// Plusieurs par sens : une ligne à branches (le métro vers Technopôle ou Georges Braque) ne se
    /// résume pas à un seul parcours, et une plage citée sur une branche resterait introuvable.
    pub route_stop_sequences: Map<Id, DirectionSequences>,
    /// routeId → directionId → tracés empruntés, du plus long au plus court. Contrairement à
    /// `route_stop_sequences`, les services partiels y restent : ce sont des courses à part entière,
    /// qu'une déviation peut viser ou non.
    pub route_patterns: Map<Id, Map<i64, Vec<RoutePattern>>>,
    /// tripId → identifiant du tracé qu'il emprunte (cf. `RoutePattern`).
    pub trip_patterns: FxHashMap<Id, Id>,
    /// routeId → nom commercial de la ligne (`route_short_name`) : « F7 », « Métro ».
    pub route_names: Map<Id, String>,
    /// routeId → nom long de la ligne (`route_long_name`) : « Boulingrin <> Georges Braque / Technopôle ».
    /// Une ligne qui n'en déclare pas n'y figure pas.
    pub route_long_names: Map<Id, String>,
    /// routeId → couleurs de la ligne (`route_color`, `route_text_color`), en « #RRGGBB ». Une ligne qui
    /// n'en déclare pas n'y figure pas.
    pub route_colors: Map<Id, RouteColors>,
    /// routeId → rang de la ligne (`route_sort_order`) : l'ordre dans lequel le réseau les présente, les
    /// trois réseaux entremêlés. Une ligne qui n'en déclare pas n'y figure pas.
    pub route_sort_orders: Map<Id, i64>,
    /// tripId → horaire théorique ordonné (pour réinsérer un arrêt supprimé absent du GTFS-RT).
    pub trip_stop_sequences: TripSchedules,
    /// tripId → départ théorique du premier arrêt, en secondes depuis minuit de la journée de service
    /// — donc au-delà de 86 400 pour une course qui déborde sur le lendemain, comme le GTFS l'écrit.
    /// Posé sur le minuit de cette journée (cf. `service_days`), il devient un instant.
    pub trip_departures: FxHashMap<Id, i64>,
    /// tripId → arrivée théorique au dernier arrêt, dans la même unité que `trip_departures`. Les
    /// deux bornent la course, seule façon de dire si elle circule à un instant donné : son départ ne
    /// suffit pas, une course partie il y a vingt minutes dessert encore des arrêts.
    pub trip_arrivals: FxHashMap<Id, i64>,
    /// serviceId → jours desservis et enveloppe de validité (`calendar.txt`). Vide lorsque le GTFS ne
    /// publie pas ce fichier — celui du réseau ne porte que des exceptions datées, qui suffisent alors
    /// à elles seules.
    pub calendars: Map<Id, ServiceCalendar>,
    /// serviceId → date `AAAAMMJJ` → `SERVICE_ADDED` ou `SERVICE_REMOVED`, depuis
    /// `calendar_dates.txt`.
    pub calendar_exceptions: Map<Id, FxHashMap<String, i64>>,
    /// serviceId → courses de ce service : l'index inverse de `trips.txt`, qui permet de parcourir une
    /// journée de service sans balayer les seize mille courses du GTFS.
    pub service_trips: Map<Id, Vec<Id>>,
    /// tripId → clé de la course qu'il assure, celle que toutes ses versions partagent (cf.
    /// `course_versions`).
    pub trip_course_keys: FxHashMap<Id, Arc<str>>,
    /// Clé de course → les identifiants qui la décrivent, un par service.
    ///
    /// Le GTFS décrit une même course autant de fois qu'il y a de services qui l'assurent : mêmes
    /// ligne, sens, arrêts, horaires et tracé, mais un `trip_id` différent à chaque fois. Le SAE se
    /// trompe de version — il annonce le samedi un vendredi —, et c'est par cet index qu'on retrouve
    /// celle qui circule vraiment ce jour-là (cf. `resolve_service_run`).
    pub course_versions: FxHashMap<Arc<str>, Vec<Id>>,
    /// stopId → libellé de l'arrêt, tel que le GTFS l'écrit.
    pub stop_names: Map<Id, String>,
    /// stopId → coordonnées du quai.
    pub stop_coordinates: Map<Id, Coordinates>,
    /// tripId → ligne, sens et destination théoriques (pour contrôler ce qu'annonce le SAE).
    pub trips: Map<Id, TripMeta>,
    /// shapeId → tracé de la course, chaque point portant son abscisse curviligne en kilomètres.
    pub shapes: FxHashMap<Id, Arc<Polyline>>,
    /// areaId → libellé des zones tarifaires (`areas.txt`, Fares v2) : « ROUEN » → « Rouen ». Le GTFS
    /// n'en dit rien par `zone_id`, que ses quais laissent vide ; c'est ce parmi quoi l'on choisit la
    /// zone d'un arrêt provisoire.
    pub fare_areas: Map<String, String>,
    /// Les stations (`location_type` = 1) : leur libellé et, si le GTFS les donne, leurs coordonnées.
    /// Ce ne sont pas des quais — rien ne s'y dessert —, mais ce à quoi un arrêt provisoire peut se
    /// rattacher comme `parent_station`.
    pub stations: Map<Id, Station>,
    /// stopId → station parente du quai (`parent_station`). Les quais d'une même station se valent
    /// comme bornes d'une modification : les quatre quais du métro à Boulingrin, que chaque course
    /// dessert selon sa branche (cf. `range_on`).
    pub parent_stations: Map<Id, Id>,
    /// stopId → quai ou station qui le remplace (`merged_stops.txt`). Le GTFS de tout Astuce fusionne
    /// les arrêts que deux réseaux partagent : ceux de TAE disparaissent au profit de ceux de TCAR, mais
    /// le temps réel de TAE continue de les citer (cf. `canonical_stop_id`).
    pub merged_stops: Map<Id, Id>,
    /// stopId → quais qui le remplacent, chacun pour une ligne et un sens (`split_stops.txt`). Le GTFS
    /// de tout Astuce éclate en plusieurs quais un arrêt que la source ne décrit que d'un tenant, et
    /// l'arrêt d'origine en disparaît, quand le temps réel de la source continue de le citer (cf.
    /// `canonical_stop_id` et `canonical_stop_ids`).
    pub split_stops: Map<Id, Vec<SplitStop>>,
    /// tripId de la source → courses qui la remplacent (`split_trips.txt`). Le GTFS de tout Astuce éclate
    /// une course que la source décrit d'un tenant en plusieurs, chacune sur son service — et souvent sa
    /// voiture —, quand le SAE continue d'annoncer la course d'origine. C'est parmi celles-là, et elles
    /// seules, qu'on cherche celle qui circule (cf. `resolve_service_run`).
    pub split_trips: Map<Id, Vec<Id>>,
    /// tripId → quais qui remplacent, sur cette course, l'arrêt que la source cite (`platform_stops.txt`).
    /// Le GTFS de tout Astuce attribue à chaque course le quai où elle part ou arrive vraiment — le métro
    /// à Boulingrin, sur A, C ou D — là où la source n'en connaît qu'un, qu'elle continue de citer (cf.
    /// `canonical_stop_id`). L'arrêt d'origine reste au GTFS : d'autres courses le desservent encore.
    pub platform_stops: Map<Id, Vec<PlatformStop>>,
    /// stopId cité par la source → quais qui le remplacent sur l'une ou l'autre course (cf. `platform_stops`).
    pub platform_targets: Map<Id, Set<Id>>,

    pub derived: DerivedIndexes,
}

impl StaticGtfs {
    /// Un GTFS vide.
    pub fn new(networks: Networks) -> Self {
        Self { networks, ..Default::default() }
    }
}

/// Les index que d'autres modules tirent de ce GTFS, bâtis à la première demande et oubliés avec lui.
#[derive(Default)]
pub struct DerivedIndexes {
    /// Service, ligne et sens → leurs courses, dans l'ordre de `service_trips` (cf. `line_trips`).
    pub trips_by_line: OnceLock<FxHashMap<(Id, Id, i64), Vec<Id>>>,
    /// Ceux que le générateur en tire pour lui-même (cf. [`DerivedIndexes::own`]).
    own: OnceLock<Box<dyn Any + Send + Sync>>,
    /// Les plages « de X à Y » déjà relevées sur ce GTFS (cf. `sibling_range_names`).
    pub sibling_ranges: SiblingRanges,
    /// Les tracés recousus des déviations (cf. `build_detour_entities`).
    pub splices: crate::detours::build_entities::Splices,
}

impl DerivedIndexes {
    /// Les index propres au générateur, tous réunis dans un même type.
    pub fn own<T: Any + Default + Send + Sync>(&self) -> &T {
        let own = self.own.get_or_init(|| Box::new(T::default()));
        own.downcast_ref().expect("un générateur n'a qu'un type d'index")
    }
}

pub struct SiblingRanges(pub Memo<Arc<Set<Arc<str>>>>);
impl Default for SiblingRanges {
    fn default() -> Self {
        Self(Memo::new(500))
    }
}

/// Le quai qui remplace un arrêt éclaté, pour une ligne et un sens donnés.
#[derive(Clone, Debug)]
pub struct SplitStop {
    pub route_id: Id,
    pub direction_id: i64,
    pub stop_id: Id,
}

/// Le quai qu'une course dessert, à ce rang, à la place de l'arrêt que la source cite.
#[derive(Clone, Debug)]
pub struct PlatformStop {
    pub stop_sequence: i64,
    pub source_stop_id: Id,
    pub stop_id: Id,
}

/// Ce que l'on sait de la course qui cite un arrêt : sa ligne et son sens départagent les quais d'un
/// arrêt éclaté, la course et le rang celui d'un arrêt attribué par course (cf.
/// `StaticGtfs.platform_stops`).
#[derive(Clone, Copy, Debug, Default)]
pub struct StopContext<'a> {
    pub route_id: Option<&'a str>,
    pub direction_id: Option<i64>,
    pub trip_id: Option<&'a str>,
    pub stop_sequence: Option<i64>,
}

/// Les couleurs d'une ligne, en « #RRGGBB ».
#[derive(Clone, Debug, PartialEq)]
pub struct RouteColors {
    pub color: String,
    pub text_color: String,
}

/// Une station du GTFS : un pôle qui regroupe des quais.
#[derive(Clone, Debug)]
pub struct Station {
    pub name: String,
    pub coordinates: Option<Coordinates>,
}

/// L'arrêt qu'un `stop_id` du temps réel désigne dans le GTFS : le quai que cette course dessert à sa
/// place (cf. `StaticGtfs.platform_stops`), celui qui le remplace sur cette ligne et dans ce sens
/// s'il a été éclaté (cf. `StaticGtfs.split_stops`), celui dans lequel il a été fusionné (cf.
/// `StaticGtfs.merged_stops`), ou lui-même. Sans ligne ni sens, un arrêt éclaté reste tel quel :
/// rien ne dit lequel de ses quais est le bon. De même sans course, pour un arrêt attribué par course.
pub fn canonical_stop_id(gtfs: &StaticGtfs, stop_id: &str, context: StopContext) -> String {
    let platform = platform_stop_of(gtfs, stop_id, context);
    let split = gtfs.split_stops.get(platform).and_then(|candidates| {
        candidates.iter().find(|candidate| {
            Some(&*candidate.route_id) == context.route_id && Some(candidate.direction_id) == context.direction_id
        })
    });
    let target = split.map_or(platform, |split| &*split.stop_id);
    gtfs.merged_stops.get(target).map_or(target, |merged| &**merged).to_owned()
}

/// Le quai que la course dessert à la place de l'arrêt cité, ou l'arrêt lui-même. Le rang, quand il est
/// connu, désigne le passage ; sans lui, l'arrêt n'est remplacé que s'il ne l'est qu'une fois sur la
/// course — une course qui y passerait deux fois sur deux quais ne dirait pas lequel est cité.
fn platform_stop_of<'a>(gtfs: &'a StaticGtfs, stop_id: &'a str, context: StopContext) -> &'a str {
    let Some(trip_id) = context.trip_id else { return stop_id };
    if !gtfs.platform_targets.contains_key(stop_id) {
        return stop_id;
    }

    let mut candidates = gtfs.platform_stops.get(trip_id).into_iter().flatten().filter(|candidate| {
        *candidate.source_stop_id == *stop_id
            && context.stop_sequence.is_none_or(|sequence| candidate.stop_sequence == sequence)
    });
    match (candidates.next(), candidates.next()) {
        (Some(only), None) => &only.stop_id,
        _ => stop_id,
    }
}

/// L'arrêt que la source cite là où la course dessert ce quai à ce rang (cf.
/// `StaticGtfs.platform_stops`), ou le quai lui-même : ce qu'ont en commun deux exemplaires d'une
/// course que le GTFS fait partir de quais différents.
pub fn source_stop_id<'a>(
    gtfs: &'a StaticGtfs,
    stop_id: &'a str,
    trip_id: &str,
    stop_sequence: Option<i64>,
) -> &'a str {
    gtfs.platform_stops
        .get(trip_id)
        .into_iter()
        .flatten()
        .find(|candidate| Some(candidate.stop_sequence) == stop_sequence && *candidate.stop_id == *stop_id)
        .map_or(stop_id, |candidate| &candidate.source_stop_id)
}

/// Tous les arrêts du GTFS qu'un `stop_id` peut désigner, quelles que soient la ligne, le sens et la
/// course : les quais qui le remplacent s'il a été éclaté, sinon le seul que donne
/// `canonical_stop_id` — auquel s'ajoutent les quais que certaines courses desservent à sa place.
pub fn canonical_stop_ids(gtfs: &StaticGtfs, stop_id: &str) -> Set<String> {
    let canonical = |stop_id: &str| canonical_stop_id(gtfs, stop_id, StopContext::default());
    let mut stop_ids: Set<String> = match gtfs.split_stops.get(stop_id) {
        None => std::iter::once(canonical(stop_id)).collect(),
        Some(splits) => splits.iter().map(|split| canonical(&split.stop_id)).collect(),
    };
    stop_ids.extend(gtfs.platform_targets.get(stop_id).into_iter().flatten().map(|platform| canonical(platform)));
    stop_ids
}

/// Lit une archive GTFS. Le travail est long — près de 600 000 passages — : l'appelant le fait hors du
/// fil des requêtes.
pub fn read_gtfs(mut archive: GtfsArchive, networks: Networks) -> Result<StaticGtfs> {
    let mut gtfs = StaticGtfs::new(networks);
    let stops_file = archive.scan("stops.txt")?;
    if stops_file.is_empty() {
        bail!("stops.txt is missing");
    }
    build_stops(&mut gtfs, stops_file)?;
    let trips_file = archive.scan("trips.txt")?;
    if trips_file.is_empty() {
        bail!("trips.txt is missing");
    }
    build_trips(&mut gtfs, trips_file)?;
    build_routes(&mut gtfs, archive.scan("routes.txt")?)?;
    gtfs.fare_areas = build_fare_areas(archive.scan("areas.txt")?)?;
    gtfs.merged_stops = build_merged_stops(archive.scan("merged_stops.txt")?)?;
    gtfs.split_stops = build_split_stops(archive.scan("split_stops.txt")?)?;
    gtfs.split_trips = build_split_trips(archive.scan("split_trips.txt")?)?;
    build_platform_stops(&mut gtfs, archive.scan("platform_stops.txt")?)?;
    gtfs.calendars = build_calendar(archive.scan("calendar.txt")?)?;
    gtfs.calendar_exceptions = build_calendar_dates(archive.scan("calendar_dates.txt")?)?;
    let scales = build_shapes(&mut gtfs, archive.scan("shapes.txt")?)?;
    let projected_stops = build_sequences(&mut gtfs, archive.scan("stop_times.txt")?, &scales)?;

    // Le GTFS actuel déclare une abscisse pour chaque arrêt : qu'il faille en projeter signale une
    // source qui a changé de forme, et un repli nettement plus fragile sur les shapes à boucle.
    if projected_stops > 0 {
        eprintln!("⚠ {projected_stops} stop distances projected onto shapes (missing shape_dist_traveled).");
    }

    build_courses(&mut gtfs);

    let itineraries: usize = gtfs.route_stop_sequences.values().flat_map(Map::values).map(Vec::len).sum();
    println!(
        "✓ Loaded {} stop names, {} routes, {itineraries} route itineraries, {} trip schedules, {} shapes, {} services, {} courses, {} merged stops, {} split stops, {} split trips, {} trips with platform stops from GTFS.",
        gtfs.stop_name_index.len(),
        gtfs.route_directions.len(),
        gtfs.trip_stop_sequences.len(),
        gtfs.shapes.len(),
        gtfs.service_trips.len(),
        gtfs.course_versions.len(),
        gtfs.merged_stops.len(),
        gtfs.split_stops.len(),
        gtfs.split_trips.len(),
        gtfs.platform_stops.len(),
    );
    Ok(gtfs)
}

/// Rend un même identifiant à toutes ses occurrences : le GTFS les répète d'un fichier à l'autre.
#[derive(Default)]
struct Interner(FxHashMap<Id, ()>);

impl Interner {
    fn id(&mut self, text: &str) -> Id {
        if let Some((known, ())) = self.0.get_key_value(text) {
            return known.clone();
        }
        let id: Id = Arc::from(text);
        self.0.insert(id.clone(), ());
        id
    }
}

fn build_stops(gtfs: &mut StaticGtfs, mut rows: CsvScanner<impl BufRead>) -> Result<()> {
    static STATION: LazyLock<Regex> = LazyLock::new(|| Regex::new(r"^[^:]+:ST:").expect("expression valide"));

    let id_column = rows.column("stop_id");
    let name_column = rows.column("stop_name");
    let parent_column = rows.column("parent_station");
    let latitude_column = rows.column("stop_lat");
    let longitude_column = rows.column("stop_lon");
    let location_type_column = rows.column("location_type");

    let mut station_names: Map<Id, String> = Map::default();
    let mut station_stop_ids: Map<Id, Set<Id>> = Map::default();
    let mut ids = Interner::default();

    while rows.advance()? {
        let (stop_id, stop_name) = (rows.text(id_column), rows.text(name_column));
        if stop_id.is_empty() || stop_name.is_empty() {
            continue;
        }
        let stop_id = ids.id(stop_id);

        let coordinates = rows
            .decimal(latitude_column)
            .zip(rows.decimal(longitude_column))
            .map(|(latitude, longitude)| Coordinates { latitude, longitude });

        if rows.text(location_type_column) == "1" {
            gtfs.stations.insert(stop_id.clone(), Station { name: stop_name.to_owned(), coordinates });
        }

        // Les stations parentes ne sont pas des quais : on les met de côté pour n'indexer que leur
        // nom (cf. plus bas), jamais leur identifiant. Chaque réseau les range sous « <réseau>:ST: ».
        if STATION.is_match(&stop_id) {
            station_names.insert(stop_id, stop_name.to_owned());
            continue;
        }

        gtfs.stop_names.insert(stop_id.clone(), stop_name.to_owned());
        if let Some(coordinates) = coordinates {
            gtfs.stop_coordinates.insert(stop_id.clone(), coordinates);
        }

        let parent = rows.text(parent_column);
        if !parent.is_empty() {
            let parent = ids.id(parent);
            gtfs.parent_stations.insert(stop_id.clone(), parent.clone());
            station_stop_ids.entry(parent).or_default().insert(stop_id.clone());
        }

        index_stop_name(gtfs, stop_name, [&stop_id]);
    }

    // Le nom du pôle diffère parfois de celui de ses quais (« Pôle Multimodal d'Oissel » pour des
    // quais « Pôle Multimodal », « Duclair Centre » pour « Centre ») : l'info trafic emploie l'un ou
    // l'autre. On rattache donc le nom de la station à ses quais — sauf s'il désigne déjà un arrêt
    // bien réel, auquel cas on ne touche à rien.
    for (station_id, station_name) in &station_names {
        let key = normalize_stop_name(station_name);
        if key.is_empty() || gtfs.stop_name_index.contains_key(&key) {
            continue;
        }
        if let Some(stop_ids) = station_stop_ids.get(station_id) {
            index_stop_name(gtfs, station_name, stop_ids);
        }
    }
    Ok(())
}

fn index_stop_name<'a>(gtfs: &mut StaticGtfs, stop_name: &str, stop_ids: impl IntoIterator<Item = &'a Id>) {
    let key = normalize_stop_name(stop_name);
    if key.is_empty() {
        return;
    }
    gtfs.stop_name_index.entry(key.clone()).or_default().extend(stop_ids.into_iter().cloned());

    let fuzzy_key = stop_name_key(stop_name);
    if !fuzzy_key.is_empty() {
        gtfs.stop_key_index.entry(fuzzy_key).or_default().insert(key);
    }
}

/// Le nom commercial (`route_short_name`), le nom long (`route_long_name`), les couleurs et le rang de
/// chaque ligne. Une ligne qui laisse une colonne vide ne figure pas dans l'index correspondant ; son
/// texte est noir par défaut quand elle a une couleur.
fn build_routes(gtfs: &mut StaticGtfs, mut rows: CsvScanner<impl BufRead>) -> Result<()> {
    let id_column = rows.column("route_id");
    let short_column = rows.column("route_short_name");
    let long_column = rows.column("route_long_name");
    let color_column = rows.column("route_color");
    let text_column = rows.column("route_text_color");
    let order_column = rows.column("route_sort_order");

    let hex = |value: &str| {
        let value = value.trim();
        (value.len() == 6 && value.bytes().all(|byte| byte.is_ascii_hexdigit())).then(|| format!("#{value}"))
    };
    while rows.advance()? {
        let route_id = rows.text(id_column);
        if route_id.is_empty() {
            continue;
        }
        let route_id: Id = Arc::from(route_id);
        let short_name = rows.text(short_column).trim();
        if !short_name.is_empty() {
            gtfs.route_names.insert(route_id.clone(), short_name.to_owned());
        }
        let long_name = rows.text(long_column).trim();
        if !long_name.is_empty() {
            gtfs.route_long_names.insert(route_id.clone(), long_name.to_owned());
        }
        if let Some(color) = hex(rows.text(color_column)) {
            let text_color = hex(rows.text(text_column)).unwrap_or_else(|| "#000000".to_owned());
            gtfs.route_colors.insert(route_id.clone(), RouteColors { color, text_color });
        }
        let order = rows.text(order_column).trim();
        if !order.is_empty()
            && order.bytes().all(|byte| byte.is_ascii_digit())
            && let Ok(order) = order.parse()
        {
            gtfs.route_sort_orders.insert(route_id, order);
        }
    }
    Ok(())
}

/// Les zones tarifaires et leur libellé. Une zone sans `area_name` est nommée par son identifiant.
fn build_fare_areas(mut rows: CsvScanner<impl BufRead>) -> Result<Map<String, String>> {
    let mut areas = Map::default();
    let id_column = rows.column("area_id");
    let name_column = rows.column("area_name");

    while rows.advance()? {
        let area_id = rows.text(id_column);
        if area_id.is_empty() {
            continue;
        }
        let name = rows.text(name_column).trim();
        areas.insert(area_id.to_owned(), if name.is_empty() { area_id } else { name }.to_owned());
    }
    Ok(areas)
}

/// Les arrêts fusionnés et ce qui les remplace. Les chaînes (A fusionné dans B, lui-même fusionné dans
/// C) sont suivies jusqu'au bout, pour que chaque entrée désigne un arrêt que le GTFS connaît encore.
fn build_merged_stops(mut rows: CsvScanner<impl BufRead>) -> Result<Map<Id, Id>> {
    let mut merged: Map<Id, Id> = Map::default();
    let id_column = rows.column("stop_id");
    let into_column = rows.column("merged_into_stop_id");

    while rows.advance()? {
        let (stop_id, into) = (rows.text(id_column), rows.text(into_column));
        if !stop_id.is_empty() && !into.is_empty() && stop_id != into {
            merged.insert(Arc::from(stop_id), Arc::from(into));
        }
    }

    for index in 0..merged.len() {
        let mut target = merged[index].clone();
        // Le compteur borne une boucle que le fichier ne devrait jamais contenir.
        for _ in 0..merged.len() {
            let Some(next) = merged.get(&target) else { break };
            target = next.clone();
        }
        merged[index] = target;
    }
    Ok(merged)
}

/// Les courses éclatées et, pour chacune, celles qui la remplacent. La course d'origine peut figurer
/// parmi elles : le GTFS garde alors son identifiant pour l'une des parts.
fn build_split_trips(mut rows: CsvScanner<impl BufRead>) -> Result<Map<Id, Vec<Id>>> {
    let mut split: Map<Id, Vec<Id>> = Map::default();
    let source_column = rows.column("source_trip_id");
    let dest_column = rows.column("dest_trip_id");

    while rows.advance()? {
        let (source, dest) = (rows.text(source_column), rows.text(dest_column));
        if source.is_empty() || dest.is_empty() {
            continue;
        }
        let entries = split.entry(Arc::from(source)).or_default();
        if !entries.iter().any(|known| **known == *dest) {
            entries.push(Arc::from(dest));
        }
    }
    Ok(split)
}

/// Les quais attribués course par course : pour chaque course, ceux qu'elle dessert à la place de
/// l'arrêt que la source cite, avec leur rang ; et pour chaque arrêt cité, l'ensemble des quais qui le
/// remplacent sur l'une ou l'autre course.
fn build_platform_stops(gtfs: &mut StaticGtfs, mut rows: CsvScanner<impl BufRead>) -> Result<()> {
    let trip_column = rows.column("trip_id");
    let sequence_column = rows.column("stop_sequence");
    let source_column = rows.column("source_stop_id");
    let dest_column = rows.column("dest_stop_id");
    let mut ids = Interner::default();

    while rows.advance()? {
        let trip_id = rows.text(trip_column);
        let source_stop_id = rows.text(source_column);
        let stop_id = rows.text(dest_column);
        if trip_id.is_empty() || source_stop_id.is_empty() || stop_id.is_empty() || source_stop_id == stop_id {
            continue;
        }
        let Some(stop_sequence) = rows.integer(sequence_column) else { continue };

        let (source_stop_id, stop_id) = (ids.id(source_stop_id), ids.id(stop_id));
        gtfs.platform_targets.entry(source_stop_id.clone()).or_default().insert(stop_id.clone());
        gtfs.platform_stops.entry(ids.id(trip_id)).or_default().push(PlatformStop {
            stop_sequence,
            source_stop_id,
            stop_id,
        });
    }
    Ok(())
}

/// Les arrêts éclatés et, pour chacun, le quai qui le remplace sur chaque ligne et dans chaque sens.
fn build_split_stops(mut rows: CsvScanner<impl BufRead>) -> Result<Map<Id, Vec<SplitStop>>> {
    let mut split: Map<Id, Vec<SplitStop>> = Map::default();
    let source_column = rows.column("source_stop_id");
    let route_column = rows.column("route_id");
    let direction_column = rows.column("route_direction");
    let dest_column = rows.column("dest_stop_id");

    while rows.advance()? {
        let (source, route_id, stop_id) = (rows.text(source_column), rows.text(route_column), rows.text(dest_column));
        let Ok(direction_id) = rows.text(direction_column).trim().parse() else { continue };
        if source.is_empty() || route_id.is_empty() || stop_id.is_empty() {
            continue;
        }
        split.entry(Arc::from(source)).or_default().push(SplitStop {
            route_id: Arc::from(route_id),
            direction_id,
            stop_id: Arc::from(stop_id),
        });
    }
    Ok(split)
}

fn build_trips(gtfs: &mut StaticGtfs, mut rows: CsvScanner<impl BufRead>) -> Result<()> {
    let route_column = rows.column("route_id");
    let trip_column = rows.column("trip_id");
    let headsign_column = rows.column("trip_headsign");
    let direction_column = rows.column("direction_id");
    let shape_column = rows.column("shape_id");
    let service_column = rows.column("service_id");
    let block_column = rows.column("block_id");

    // routeId → directionId → set de headsigns
    let mut grouped: Map<Id, Map<i64, Set<Id>>> = Map::default();
    let mut ids = Interner::default();

    while rows.advance()? {
        let route_id = rows.text(route_column);
        let Some(direction_id) = rows.integer(direction_column) else { continue };
        if route_id.is_empty() {
            continue;
        }

        let route_id = ids.id(route_id);
        let headsign = ids.id(rows.text(headsign_column));
        let trip_id = rows.text(trip_column);
        if !trip_id.is_empty() {
            let trip_id: Id = Arc::from(trip_id);
            let service_id = ids.id(rows.text(service_column));
            if !service_id.is_empty() {
                gtfs.service_trips.entry(service_id.clone()).or_default().push(trip_id.clone());
            }
            let meta = TripMeta {
                route_id: route_id.clone(),
                direction_id,
                headsign: headsign.clone(),
                shape_id: ids.id(rows.text(shape_column)),
                service_id,
                block_id: ids.id(rows.text(block_column)),
            };
            gtfs.trips.insert(trip_id, meta);
        }

        let headsigns = grouped.entry(route_id).or_default().entry(direction_id).or_default();
        if !headsign.is_empty() {
            headsigns.insert(headsign);
        }
    }

    for (route_id, directions) in grouped {
        let directions = directions
            .into_iter()
            .map(|(direction_id, headsigns)| RouteDirection {
                direction_id,
                headsigns: headsigns.iter().map(|headsign| headsign.to_string()).collect(),
            })
            .collect();
        gtfs.route_directions.insert(route_id, directions);
    }
    Ok(())
}

/// Regroupe les courses par ce qu'elles sont réellement, par-delà leurs identifiants.
///
/// Le GTFS décrit une même course une fois par service qui l'assure — mêmes ligne, sens, arrêts,
/// horaires et tracé, mais un `trip_id` par exemplaire. Le SAE, lui, n'annonce pas toujours celui du
/// jour : il sort le samedi un vendredi. Cet index permet de retrouver l'exemplaire qui circule
/// vraiment (cf. `resolve_service_run`).
///
/// La clé se limite à la ligne, au sens et au quai de départ avec son horaire : c'est assez pour
/// désigner une course, et les jours où deux d'entre elles se confondent, aucune clé plus fine ne
/// tranche mieux — les exemplaires en cause circulent alors ensemble, et c'est l'horaire qui départage.
/// Le quai, en revanche, ne peut pas être omis : sans lui, des courses bel et bien distinctes se
/// retrouveraient confondues par milliers.
fn build_courses(gtfs: &mut StaticGtfs) {
    for (trip_id, meta) in &gtfs.trips {
        let origin = gtfs.trip_stop_sequences.get(trip_id).and_then(|schedule| schedule.stop_ids().first());
        let departure = gtfs.trip_departures.get(trip_id);
        // Course sans horaire : elle n'a pas de quoi être rapprochée de quoi que ce soit.
        let (Some(origin), Some(departure)) = (origin, departure) else { continue };

        let key: Arc<str> = course_key(&meta.route_id, meta.direction_id, origin, *departure).into();
        let versions = gtfs.course_versions.entry(key.clone()).or_default();
        versions.push(trip_id.clone());
        gtfs.trip_course_keys.insert(trip_id.clone(), key);
    }
}

/// La clé d'une course : sa ligne, son sens, le quai de son premier arrêt et son départ en secondes
/// depuis le minuit de la journée de service (cf. `build_courses`).
pub fn course_key(route_id: &str, direction_id: i64, stop_id: &str, departure: i64) -> String {
    format!("{route_id}|{direction_id}|{stop_id}|{departure}")
}

/// Colonnes des jours de `calendar.txt`, du lundi au dimanche — l'ordre de `ServiceCalendar.weekdays`.
const DAY_COLUMNS: [&str; 7] = ["monday", "tuesday", "wednesday", "thursday", "friday", "saturday", "sunday"];

/// Calendriers hebdomadaires de `calendar.txt`. Un fichier qui ne déclare pas toutes ses colonnes de
/// jours est ignoré en bloc : un service dont on ne saurait pas quels jours il dessert vaudrait moins
/// que pas de service du tout, puisqu'il ferait circuler des courses n'importe quand.
fn build_calendar(mut rows: CsvScanner<impl BufRead>) -> Result<Map<Id, ServiceCalendar>> {
    let mut calendars = Map::default();
    let id_column = rows.column("service_id");
    let start_column = rows.column("start_date");
    let end_column = rows.column("end_date");
    let day_columns = DAY_COLUMNS.map(|day| rows.column(day));
    if day_columns.iter().any(Option::is_none) {
        return Ok(calendars);
    }

    while rows.advance()? {
        let service_id = rows.text(id_column);
        if service_id.is_empty() {
            continue;
        }
        let calendar = ServiceCalendar {
            weekdays: day_columns.map(|column| rows.text(column) == "1"),
            start_date: rows.text(start_column).to_owned(),
            end_date: rows.text(end_column).to_owned(),
        };
        calendars.insert(Arc::from(service_id), calendar);
    }
    Ok(calendars)
}

/// Exceptions datées de `calendar_dates.txt`, indexées par service puis par date. Le GTFS du réseau
/// n'emploie que ce fichier — chaque journée de chaque service y est énumérée en ajout — mais rien
/// n'oblige son producteur à s'y tenir, et un GTFS classique s'en sert au contraire pour amender un
/// calendrier hebdomadaire.
fn build_calendar_dates(mut rows: CsvScanner<impl BufRead>) -> Result<Map<Id, FxHashMap<String, i64>>> {
    let mut exceptions: Map<Id, FxHashMap<String, i64>> = Map::default();
    let id_column = rows.column("service_id");
    let date_column = rows.column("date");
    let type_column = rows.column("exception_type");

    while rows.advance()? {
        let (service_id, date) = (rows.text(id_column), rows.text(date_column));
        let Some(exception_type) = rows.integer(type_column) else { continue };
        if service_id.is_empty() || date.is_empty() {
            continue;
        }
        exceptions.entry(Arc::from(service_id)).or_default().insert(date.to_owned(), exception_type);
    }
    Ok(exceptions)
}

/// À partir de shapes.txt, construit les tracés des courses et, pour chacun, le facteur qui ramène
/// les `shape_dist_traveled` du GTFS à nos kilomètres.
///
/// L'abscisse curviligne de chaque point est **recalculée** plutôt que reprise : le GTFS ne spécifie
/// pas l'unité de `shape_dist_traveled`, que le producteur choisit (ici des kilomètres, mais rien ne
/// l'y oblige et rien n'annoncerait un changement). Le rapport entre la longueur déclarée du tracé et
/// celle qu'on vient de mesurer donne cette unité, et le même facteur remet ensuite à l'échelle les
/// abscisses des arrêts (cf. `build_sequences`). `NaN` lorsque le tracé n'en déclare aucune.
fn build_shapes(gtfs: &mut StaticGtfs, mut rows: CsvScanner<impl BufRead>) -> Result<FxHashMap<Id, f64>> {
    let mut scales = FxHashMap::default();
    let id_column = rows.column("shape_id");
    let latitude_column = rows.column("shape_pt_lat");
    let longitude_column = rows.column("shape_pt_lon");
    let sequence_column = rows.column("shape_pt_sequence");
    let distance_column = rows.column("shape_dist_traveled");

    /// Un point de shapes.txt, avant tri et cumul des distances : son rang, lui, et l'abscisse déclarée.
    type ShapeRow = (i64, Coordinates, Option<f64>);
    let mut collected: Map<Id, Vec<ShapeRow>> = Map::default();

    while rows.advance()? {
        let shape_id = rows.text(id_column);
        let coordinates = rows.decimal(latitude_column).zip(rows.decimal(longitude_column));
        let (Some((latitude, longitude)), Some(sequence)) = (coordinates, rows.integer(sequence_column)) else {
            continue;
        };
        if shape_id.is_empty() {
            continue;
        }
        let row = (sequence, Coordinates { latitude, longitude }, rows.decimal(distance_column));
        match collected.get_mut(shape_id) {
            Some(points) => points.push(row),
            None => drop(collected.insert(Arc::from(shape_id), vec![row])),
        }
    }

    for (shape_id, mut points) in collected {
        // Un point seul ne fait pas un segment : rien à y projeter.
        if points.len() < 2 {
            continue;
        }
        points.sort_by_key(|(sequence, ..)| *sequence);
        let declared = points.last().and_then(|(.., declared)| *declared);
        let shape = Polyline::new(points.into_iter().map(|(_, point, _)| point).collect());
        if let Some(declared) = declared.filter(|declared| declared.is_finite() && *declared > 0.0) {
            scales.insert(shape_id.clone(), shape.extent() / declared);
        }
        gtfs.shapes.insert(shape_id, Arc::new(shape));
    }
    Ok(scales)
}

/// À partir de stop_times, construit :
///  - `route_stop_sequences` : par (routeId, directionId), les itinéraires distincts empruntés — sert
///    à étendre les plages « de X à Y » ;
///  - `route_patterns` et `trip_patterns` : les tracés empruntés, services partiels compris, et celui
///    de chaque course — une déviation peut ne viser que certains d'entre eux ;
///  - `trip_stop_sequences` : par tripId, l'horaire théorique ordonné — sert à réinsérer un arrêt
///    supprimé absent du GTFS-RT, avec son stop_sequence, et à situer un véhicule sur sa course ;
///  - `trip_departures` et `trip_arrivals` : par tripId, le départ du premier arrêt et l'arrivée au
///    dernier — le premier sert à distinguer le véhicule qui attend son départ de celui que la source
///    a perdu (cf. `VehicleRegistry`), les deux ensemble à dire quelles courses circulent dans
///    l'heure à venir (cf. `scheduled_trip_updates`).
///
/// Chaque arrêt y reçoit son abscisse curviligne sur la shape de la course, remise à l'échelle de nos
/// kilomètres par le facteur qu'a déduit `build_shapes`. `projected_stops` compte les arrêts pour
/// lesquels il a fallu se rabattre sur une projection des coordonnées, faute d'abscisse déclarée.
fn build_sequences(
    gtfs: &mut StaticGtfs,
    rows: CsvScanner<impl BufRead>,
    scales: &FxHashMap<Id, f64>,
) -> Result<usize> {
    let mut projected_stops = 0;

    // Seules comptent les courses que `trips.txt` décrit.
    let accept = |trip_id: &str| gtfs.trips.get_key_value(trip_id).map(|(id, _)| id.clone());
    let Some(times) = read_stop_times(rows, accept)? else { return Ok(projected_stops) };

    // Itinéraires distincts de chaque (route, sens), dédupliqués par suite de quais : ce sont les
    // tracés empruntés, que l'on compte au passage.
    let mut patterns: Map<(Id, i64), Map<Id, RoutePattern>> = Map::default();
    // Un même quai revient sur toutes les courses d'une shape : sa projection ne se calcule qu'une fois.
    let mut projected: FxHashMap<(Id, Id), f64> = FxHashMap::default();
    // Parcours déjà rencontrés, par empreinte : des dizaines de courses suivent chacun d'eux.
    let mut known: FxHashMap<(Id, u64), Vec<Layout>> = FxHashMap::default();
    let mut layouts: Vec<Arc<StopLayout>> = Vec::with_capacity(times.trip_ids.len());

    for (trip, trip_id) in times.trip_ids.iter().enumerate() {
        let meta = &gtfs.trips[trip_id];
        let candidates = known.entry((meta.shape_id.clone(), layout_hash(&times, trip))).or_default();
        let position = candidates.iter().position(|candidate| same_layout(&times, candidate.trip, trip));
        let layout = match position {
            Some(position) => &candidates[position],
            None => {
                candidates.push(build_layout(gtfs, &times, trip, &meta.shape_id, scales, &mut projected));
                candidates.last().expect("le parcours vient d'y être versé")
            }
        };

        layouts.push(layout.stops.clone());
        projected_stops += layout.projected_stops;
        gtfs.trip_patterns.insert(trip_id.clone(), layout.pattern_id.clone());
        if let Some(departure) = times.trip_departures[trip] {
            gtfs.trip_departures.insert(trip_id.clone(), departure);
        }
        if let Some(arrival) = times.trip_arrivals[trip] {
            gtfs.trip_arrivals.insert(trip_id.clone(), arrival);
        }

        patterns
            .entry((meta.route_id.clone(), meta.direction_id))
            .or_default()
            .entry(layout.pattern_id.clone())
            .or_insert_with(|| RoutePattern {
                pattern_id: layout.pattern_id.clone(),
                shape_id: meta.shape_id.clone(),
                stops: layout
                    .stops
                    .stop_ids
                    .iter()
                    .map(|stop_id| OrderedStop {
                        stop_id: stop_id.clone(),
                        name: normalize_stop_name(gtfs.stop_names.get(stop_id).map_or("", String::as_str)),
                    })
                    .collect(),
                trip_count: 0,
            })
            .trip_count += 1;
    }

    for ((route_id, direction_id), variants) in patterns {
        let mut list: Vec<RoutePattern> = variants.into_values().collect();
        list.sort_by(|a, b| b.stops.len().cmp(&a.stops.len()).then(b.trip_count.cmp(&a.trip_count)));

        gtfs.route_stop_sequences.entry(route_id.clone()).or_default().insert(direction_id, maximal_variants(&list));
        gtfs.route_patterns.entry(route_id).or_default().insert(direction_id, list);
    }

    gtfs.trip_stop_sequences = TripSchedules::new(times.trip_ids, times.arrivals, layouts);
    Ok(projected_stops)
}

/// Un parcours rencontré : la première course qui le suit, et ce que toutes en partagent.
struct Layout {
    trip: usize,
    stops: Arc<StopLayout>,
    pattern_id: Id,
    projected_stops: usize,
}

/// Une empreinte du parcours de la course, à confirmer par `same_layout`.
fn layout_hash(times: &StopTimes, trip: usize) -> u64 {
    hash_of((&times.stops[times.rows(trip)], &times.stop_sequences[times.rows(trip)]))
}

/// Vrai si deux courses desservent les mêmes quais, aux mêmes rangs et aux mêmes abscisses déclarées.
fn same_layout(times: &StopTimes, a: usize, b: usize) -> bool {
    let (a, b) = (times.rows(a), times.rows(b));
    times.stops[a.clone()] == times.stops[b.clone()]
        && times.stop_sequences[a.clone()] == times.stop_sequences[b.clone()]
        && times.distances[a].iter().zip(&times.distances[b]).all(|(a, b)| a.to_bits() == b.to_bits())
}

/// Le parcours de la course, ses abscisses ramenées à nos kilomètres.
fn build_layout(
    gtfs: &StaticGtfs,
    times: &StopTimes,
    trip: usize,
    shape_id: &Id,
    scales: &FxHashMap<Id, f64>,
    projected: &mut FxHashMap<(Id, Id), f64>,
) -> Layout {
    let shape = gtfs.shapes.get(shape_id);
    let scale = scales.get(shape_id);
    let mut stops = StopLayout::default();
    let mut projected_stops = 0;

    for row in times.rows(trip) {
        let stop_id = &times.stop_ids[times.stops[row] as usize];
        let declared = times.distances[row];
        stops.stop_ids.push(stop_id.clone());
        stops.stop_sequences.push(times.stop_sequences[row]);
        if let Some(scale) = scale
            && declared.is_finite()
        {
            stops.distances.push(declared * scale);
            continue;
        }

        // Abscisse d'un quai sur une shape, obtenue en y projetant ses coordonnées. Repli employé quand
        // stop_times.txt ne déclare pas d'abscisse exploitable : il est nettement moins sûr que la valeur
        // déclarée, un quai desservi deux fois par une shape à boucle s'y projetant indifféremment sur l'un
        // ou l'autre passage.
        let distance = shape.map_or(f64::NAN, |shape| {
            *projected.entry((shape_id.clone(), stop_id.clone())).or_insert_with(|| {
                let coordinates = gtfs.stop_coordinates.get(stop_id);
                coordinates
                    .and_then(|coordinates| project_on_shape(shape, *coordinates, None))
                    .map_or(f64::NAN, |projection| projection.distance)
            })
        });
        projected_stops += usize::from(distance.is_finite());
        stops.distances.push(distance);
    }

    let pattern_id = pattern_id_of(&stops.stop_ids);
    Layout { trip, stops: Arc::new(stops), pattern_id, projected_stops }
}

/// Le `start_time` d'une course pour son `TripDescriptor` : son premier départ de `stop_times.txt`,
/// seule valeur admise pour une course hors `frequencies.txt` — et le GTFS n'en a pas. `None`
/// pour une course qu'il ne connaît pas.
pub fn start_time_of(gtfs: &StaticGtfs, trip_id: &str) -> Option<String> {
    let departure = gtfs.trip_departures.get(trip_id)?;
    Some(format!("{:02}:{:02}:{:02}", departure / 3600, departure / 60 % 60, departure % 60))
}

/// L'identifiant d'un tracé emprunté : une empreinte de sa suite de quais. Elle ne dépend que des
/// arrêts, et survit donc à une régénération du GTFS qui ne les touche pas.
fn pattern_id_of(stop_ids: &[Id]) -> Id {
    let hash = Sha1::digest(stop_ids.join(">"));
    hash[..6].iter().map(|byte| format!("{byte:02x}")).collect::<String>().into()
}

/// Ne garde que les itinéraires qui ne sont pas déjà contenus dans un plus long : un service partiel
/// (« Boulingrin > Saint-Sever ») n'apporte rien face au parcours complet de sa branche, alors que
/// deux branches distinctes se conservent l'une l'autre. Les listes restent ainsi courtes (une à deux
/// entrées par sens, le plus souvent une seule).
fn maximal_variants(list: &[RoutePattern]) -> Vec<Arc<[OrderedStop]>> {
    // La liste arrive déjà rangée du plus long au plus court.
    let mut kept: Vec<Arc<[OrderedStop]>> = Vec::new();
    for variant in list {
        if !kept.iter().any(|candidate| is_subsequence(&variant.stops, candidate)) {
            kept.push(variant.stops.clone());
        }
    }
    kept
}

/// Vrai si tous les quais de `needle` apparaissent dans `haystack`, dans le même ordre.
fn is_subsequence(needle: &[OrderedStop], haystack: &[OrderedStop]) -> bool {
    let mut remaining = needle.iter().peekable();
    for stop in haystack {
        remaining.next_if(|wanted| wanted.stop_id == stop.stop_id);
    }
    remaining.peek().is_none()
}

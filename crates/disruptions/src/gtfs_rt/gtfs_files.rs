use std::fs::File;
use std::io::{BufRead, BufReader, Empty, empty};
use std::sync::Arc;

use anyhow::Result;
use rustc_hash::FxHashMap;
use zip::ZipArchive;
use zip::read::ZipFile;
use zip::result::ZipError;

use crate::utils::collections::Id;
use crate::utils::parse::{leading_float, leading_integer};

/// Une archive GTFS. Elle reste sur le disque, et ses fichiers se décompressent à mesure qu'on les lit : celui des
/// horaires pèse à lui seul 35 Mo, qui n'ont jamais à tenir en mémoire.
pub struct GtfsArchive(ZipArchive<BufReader<File>>);

impl GtfsArchive {
    pub fn new(file: File) -> Result<Self> {
        Ok(Self(ZipArchive::new(BufReader::new(file))?))
    }

    /// Parcourt un fichier de l'archive, vide s'il n'y figure pas.
    pub fn scan(&mut self, name: &str) -> Result<CsvScanner<impl BufRead>> {
        CsvScanner::new(match self.0.by_name(name) {
            Ok(file) => Source::Archive(Box::new(BufReader::with_capacity(1 << 16, file))),
            Err(ZipError::FileNotFound) => Source::Missing(empty()),
            Err(cause) => return Err(cause.into()),
        })
    }
}

/// Un fichier de l'archive, ou rien.
enum Source<'a> {
    Archive(Box<BufReader<ZipFile<'a, BufReader<File>>>>),
    Missing(Empty),
}

impl std::io::Read for Source<'_> {
    fn read(&mut self, buffer: &mut [u8]) -> std::io::Result<usize> {
        match self {
            Self::Archive(file) => file.read(buffer),
            Self::Missing(nothing) => nothing.read(buffer),
        }
    }
}

impl BufRead for Source<'_> {
    fn fill_buf(&mut self) -> std::io::Result<&[u8]> {
        match self {
            Self::Archive(file) => file.fill_buf(),
            Self::Missing(nothing) => nothing.fill_buf(),
        }
    }

    fn consume(&mut self, amount: usize) {
        match self {
            Self::Archive(file) => file.consume(amount),
            Self::Missing(nothing) => nothing.consume(amount),
        }
    }
}

/// Parcourt un CSV ligne à ligne, sans jamais en tenir plus d'une. Les lignes vides sont passées, une marque d'ordre
/// des octets en tête est écartée.
pub struct CsvScanner<R> {
    source: R,
    /// La ligne courante, et ses champs.
    line: String,
    bytes: Vec<u8>,
    fields: Vec<(usize, usize)>,
    /// Les champs de la ligne courante, quand elle porte des guillemets.
    quoted: Option<Vec<String>>,
    /// Les colonnes de l'en-tête ; aucune pour un fichier vide.
    header: Vec<String>,
}

/// Le rang d'une colonne ; `None` pour une colonne que le fichier ne porte pas.
pub type Column = Option<usize>;

impl<R: BufRead> CsvScanner<R> {
    pub fn new(source: R) -> Result<Self> {
        let mut scanner = Self {
            source,
            line: String::new(),
            bytes: Vec::new(),
            fields: Vec::new(),
            quoted: None,
            header: Vec::new(),
        };
        if scanner.advance()? {
            let columns = (0..scanner.width()).map(|column| scanner.text(Some(column)));
            scanner.header = columns.map(|column| column.trim_start_matches('\u{feff}').to_owned()).collect();
        }
        Ok(scanner)
    }

    /// Vrai si le fichier manque, ou s'il n'a pas même d'en-tête.
    pub fn is_empty(&self) -> bool {
        self.header.is_empty()
    }

    pub fn column(&self, name: &str) -> Column {
        self.header.iter().position(|column| column == name)
    }

    fn width(&self) -> usize {
        self.quoted.as_ref().map_or(self.fields.len(), Vec::len)
    }

    /// Passe à la ligne suivante ; `false` au bout du fichier.
    pub fn advance(&mut self) -> Result<bool> {
        loop {
            self.bytes.clear();
            if self.source.read_until(b'\n', &mut self.bytes)? == 0 {
                return Ok(false);
            }
            let line = self.bytes.strip_suffix(b"\n").unwrap_or(&self.bytes);
            let line = line.strip_suffix(b"\r").unwrap_or(line);
            if line.is_empty() {
                continue;
            }

            self.line.clear();
            match std::str::from_utf8(line) {
                Ok(line) => self.line.push_str(line),
                Err(_) => self.line.push_str(&String::from_utf8_lossy(line)),
            }

            self.fields.clear();
            let mut start = 0;
            let mut quoted = false;
            for (index, byte) in self.line.bytes().enumerate() {
                match byte {
                    b',' => {
                        self.fields.push((start, index));
                        start = index + 1;
                    }
                    b'"' => quoted = true,
                    _ => {}
                }
            }
            self.fields.push((start, self.line.len()));
            self.quoted = quoted.then(|| parse_quoted_line(&self.line));
            return Ok(true);
        }
    }

    /// La valeur de la colonne ; vide si la ligne ne la porte pas.
    pub fn text(&self, column: Column) -> &str {
        let Some(column) = column else { return "" };
        match &self.quoted {
            Some(fields) => fields.get(column).map_or("", String::as_str),
            None => self.fields.get(column).map_or("", |&(start, end)| &self.line[start..end]),
        }
    }

    pub fn integer(&self, column: Column) -> Option<i64> {
        leading_integer(self.text(column))
    }

    pub fn decimal(&self, column: Column) -> Option<f64> {
        leading_float(self.text(column))
    }

    pub fn time(&self, column: Column) -> Option<i64> {
        parse_service_time(self.text(column))
    }
}

fn parse_quoted_line(line: &str) -> Vec<String> {
    let mut fields = Vec::new();
    let mut current = String::new();
    let mut in_quotes = false;
    let mut chars = line.chars().peekable();

    while let Some(char) = chars.next() {
        match char {
            '"' if in_quotes => {
                if chars.next_if_eq(&'"').is_some() {
                    current.push('"');
                } else {
                    in_quotes = false;
                }
            }
            '"' => in_quotes = true,
            ',' if !in_quotes => fields.push(std::mem::take(&mut current)),
            _ => current.push(char),
        }
    }

    fields.push(current);
    fields
}

/// Un horaire GTFS (« 07:04:00 ») en secondes depuis minuit de la journée de service, ou `None` s'il
/// ne s'écrit pas ainsi. Les heures au-delà de 24 sont légitimes et se conservent telles quelles :
/// « 25:10:00 » est une course de la journée de la veille qui déborde sur le lendemain.
pub fn parse_service_time(value: &str) -> Option<i64> {
    let mut parts = value.split(':');
    let hours = leading_integer(parts.next()?)?;
    let minutes = leading_integer(parts.next()?)?;
    let seconds = parts.next().map_or(Some(0), leading_integer)?;
    Some(hours * 3600 + minutes * 60 + seconds)
}

/// L'absence d'heure dans une colonne d'entiers.
const NO_TIME: i32 = i32::MIN;

/// Une heure telle que la range une colonne d'entiers.
fn pack_time(seconds: Option<i64>) -> i32 {
    seconds.and_then(|seconds| i32::try_from(seconds).ok()).unwrap_or(NO_TIME)
}

/// Les passages de `stop_times.txt`, regroupés par course et rangés par `stop_sequence`, en colonnes. Les passages de la
/// course `i` vont de `starts[i]` à `starts[i + 1]`.
#[derive(Default)]
pub struct StopTimes {
    /// Les courses, dans l'ordre où le fichier les cite.
    pub trip_ids: Vec<Id>,
    starts: Vec<u32>,
    pub stop_ids: Vec<Id>,
    /// Rang de l'arrêt dans `stop_ids`.
    pub stops: Vec<u32>,
    pub stop_sequences: Vec<i32>,
    /// `shape_dist_traveled`, dans l'unité du producteur ; `NaN` quand il manque.
    pub distances: Vec<f64>,
    /// Course → ses arrivées.
    pub arrivals: ArrivalTimes,
    /// Course → départ de son premier arrêt qui en ait un.
    pub trip_departures: Vec<Option<i64>>,
    /// Course → arrivée à son dernier arrêt qui en ait une.
    pub trip_arrivals: Vec<Option<i64>>,
}

impl StopTimes {
    /// Les rangs des passages de la course.
    pub fn rows(&self, trip: usize) -> std::ops::Range<usize> {
        self.starts[trip] as usize..self.starts[trip + 1] as usize
    }
}

/// Les arrivées de chaque course. Elles se comptent depuis la première, si bien que les courses d'une même ligne n'en
/// ont que quelques suites différentes, partagées : c'est dix fois moins que de les garder toutes.
#[derive(Default)]
pub struct ArrivalTimes {
    trips: Vec<TripArrivals>,
    /// Les suites, bout à bout.
    offsets: Vec<i32>,
}

#[derive(Clone, Copy)]
struct TripArrivals {
    base: i32,
    start: u32,
    len: u32,
}

/// Les arrivées d'une course (cf. [`ArrivalTimes`]).
#[derive(Clone, Copy, Debug)]
pub struct Arrivals<'a> {
    base: i32,
    offsets: &'a [i32],
}

impl<'a> Arrivals<'a> {
    pub fn len(&self) -> usize {
        self.offsets.len()
    }

    pub fn is_empty(&self) -> bool {
        self.offsets.is_empty()
    }

    /// L'arrivée à l'arrêt de ce rang, `None` quand elle manque.
    pub fn get(&self, index: usize) -> Option<i64> {
        let offset = self.offsets[index];
        (offset != NO_TIME).then(|| i64::from(self.base) + i64::from(offset))
    }

    pub fn first(&self) -> Option<i64> {
        if self.is_empty() { None } else { self.get(0) }
    }

    pub fn last(&self) -> Option<i64> {
        if self.is_empty() { None } else { self.get(self.len() - 1) }
    }

    pub fn iter(&self) -> impl Iterator<Item = Option<i64>> + use<'a> {
        let arrivals = *self;
        (0..self.len()).map(move |index| arrivals.get(index))
    }
}

impl ArrivalTimes {
    /// Les arrivées de la course de ce rang.
    pub fn get(&self, trip: usize) -> Arrivals<'_> {
        let TripArrivals { base, start, len } = self.trips[trip];
        Arrivals { base, offsets: &self.offsets[start as usize..(start + len) as usize] }
    }

    fn shrink_to_fit(&mut self) {
        self.trips.shrink_to_fit();
        self.offsets.shrink_to_fit();
    }

    /// Range les arrivées de la course suivante. `known` retient les suites déjà rencontrées, par empreinte.
    fn push(&mut self, arrivals: &mut [i32], known: &mut FxHashMap<u64, Vec<u32>>) {
        let base = arrivals.iter().copied().find(|arrival| *arrival != NO_TIME).unwrap_or(0);
        for arrival in arrivals.iter_mut().filter(|arrival| **arrival != NO_TIME) {
            *arrival -= base;
        }

        let len = arrivals.len() as u32;
        let same = known.entry(hash_of(&*arrivals)).or_default();
        let start = same.iter().copied().find(|&start| {
            let start = start as usize;
            self.offsets.get(start..start + arrivals.len()) == Some(&*arrivals)
        });
        let start = start.unwrap_or_else(|| {
            let start = self.offsets.len() as u32;
            self.offsets.extend_from_slice(arrivals);
            same.push(start);
            start
        });
        self.trips.push(TripArrivals { base, start, len });
    }
}

pub fn hash_of(value: impl std::hash::Hash) -> u64 {
    use std::hash::BuildHasher;
    rustc_hash::FxBuildHasher.hash_one(value)
}

/// Un passage de `stop_times.txt`.
#[derive(Clone, Copy)]
struct Row {
    stop: u32,
    stop_sequence: i32,
    arrival: i32,
    distance: f64,
}

/// Lit `stop_times.txt` ; `accept` rend l'identifiant des courses à garder. `None` s'il lui manque une colonne.
pub fn read_stop_times(
    mut rows: CsvScanner<impl BufRead>,
    accept: impl Fn(&str) -> Option<Id>,
) -> Result<Option<StopTimes>> {
    let trip_column = rows.column("trip_id");
    let stop_column = rows.column("stop_id");
    let sequence_column = rows.column("stop_sequence");
    let distance_column = rows.column("shape_dist_traveled");
    let departure_column = rows.column("departure_time");
    let arrival_column = rows.column("arrival_time");
    if trip_column.is_none() || stop_column.is_none() || sequence_column.is_none() {
        return Ok(None);
    }

    let mut times = StopTimes::default();
    let mut trip_ranks: FxHashMap<Id, u32> = FxHashMap::default();
    let mut stop_ranks: FxHashMap<Id, u32> = FxHashMap::default();
    // Rangs des arrêts qui ont fourni le départ et l'arrivée retenus pour chaque course : le fichier
    // n'est pas tenu d'être ordonné, et seuls le premier et le dernier arrêt bornent la course.
    let mut departures: Vec<(i64, Option<i64>)> = Vec::new();
    let mut terminals: Vec<(i64, Option<i64>)> = Vec::new();
    // Les lignes d'une course se suivent : la dernière lue est presque toujours la bonne.
    let mut last: Option<u32> = None;

    // Les passages dans l'ordre du fichier, et ceux des courses qui y reviennent après une autre.
    let mut collected: Vec<Row> = Vec::new();
    let mut starts: Vec<u32> = Vec::new();
    let mut strays: Vec<(u32, Row)> = Vec::new();

    while rows.advance()? {
        let trip_id = rows.text(trip_column);
        let stop_id = rows.text(stop_column);
        if trip_id.is_empty() || stop_id.is_empty() {
            continue;
        }
        let known = last
            .filter(|&trip| *times.trip_ids[trip as usize] == *trip_id)
            .or_else(|| trip_ranks.get(trip_id).copied());
        let accepted = if known.is_none() { accept(trip_id) } else { None };
        if known.is_none() && accepted.is_none() {
            continue;
        }
        let Some(stop_sequence) = rows.integer(sequence_column) else { continue };

        let trip = known.unwrap_or_else(|| {
            let id = accepted.expect("une course neuve est acceptée");
            let rank = times.trip_ids.len() as u32;
            times.trip_ids.push(id.clone());
            trip_ranks.insert(id, rank);
            departures.push((i64::MAX, None));
            terminals.push((i64::MIN, None));
            starts.push(collected.len() as u32);
            rank
        });
        last = Some(trip);
        let stop = stop_ranks.get(stop_id).copied().unwrap_or_else(|| {
            let id: Id = Arc::from(stop_id);
            let rank = times.stop_ids.len() as u32;
            times.stop_ids.push(id.clone());
            stop_ranks.insert(id, rank);
            rank
        });

        let departure = rows.time(departure_column);
        let first = &mut departures[trip as usize];
        if departure.is_some() && stop_sequence < first.0 {
            *first = (stop_sequence, departure);
        }
        let arrival = rows.time(arrival_column);
        let terminal = &mut terminals[trip as usize];
        if arrival.is_some() && stop_sequence > terminal.0 {
            *terminal = (stop_sequence, arrival);
        }

        let row = Row {
            stop,
            stop_sequence: stop_sequence as i32,
            arrival: pack_time(arrival),
            distance: rows.decimal(distance_column).unwrap_or(f64::NAN),
        };
        if trip as usize + 1 == times.trip_ids.len() { collected.push(row) } else { strays.push((trip, row)) }
    }
    drop((trip_ranks, stop_ranks));
    starts.push(collected.len() as u32);

    let mut known: FxHashMap<u64, Vec<u32>> = FxHashMap::default();
    let mut trip_rows: Vec<Row> = Vec::new();
    let mut arrivals: Vec<i32> = Vec::new();
    let count = collected.len() + strays.len();
    times.stops.reserve_exact(count);
    times.stop_sequences.reserve_exact(count);
    times.distances.reserve_exact(count);
    times.starts.push(0);
    for trip in 0..times.trip_ids.len() {
        trip_rows.clear();
        trip_rows.extend_from_slice(&collected[starts[trip] as usize..starts[trip + 1] as usize]);
        if !strays.is_empty() {
            trip_rows.extend(strays.iter().filter(|(stray, _)| *stray as usize == trip).map(|(_, row)| *row));
        }
        // À rang égal, dans l'ordre du fichier.
        trip_rows.sort_by_key(|row| row.stop_sequence);

        times.stops.extend(trip_rows.iter().map(|row| row.stop));
        times.stop_sequences.extend(trip_rows.iter().map(|row| row.stop_sequence));
        times.distances.extend(trip_rows.iter().map(|row| row.distance));
        times.starts.push(times.stops.len() as u32);
        arrivals.clear();
        arrivals.extend(trip_rows.iter().map(|row| row.arrival));
        times.arrivals.push(&mut arrivals, &mut known);
    }
    times.arrivals.shrink_to_fit();
    times.trip_departures = departures.into_iter().map(|(_, time)| time).collect();
    times.trip_arrivals = terminals.into_iter().map(|(_, time)| time).collect();
    Ok(Some(times))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_line_with_quotes_reads_like_the_others() {
        let mut rows = CsvScanner::new("\u{feff}a,b,c\r\n1,\"x, \"\"y\"\"\",3\r\n\r\n4,5\n".as_bytes()).unwrap();
        let (a, b, c) = (rows.column("a"), rows.column("b"), rows.column("c"));
        assert!(rows.advance().unwrap());
        assert_eq!((rows.text(a), rows.text(b), rows.text(c)), ("1", "x, \"y\"", "3"));
        assert!(rows.advance().unwrap());
        assert_eq!((rows.integer(a), rows.text(b), rows.text(c), rows.text(None)), (Some(4), "5", "", ""));
        assert!(!rows.advance().unwrap());
    }

    #[test]
    fn trips_running_alike_share_their_arrivals() {
        let text = "trip_id,arrival_time,stop_id,stop_sequence\n\
            t1,08:00:00,A,1\nt1,,B,2\nt1,08:05:00,C,3\nt2,09:00:00,A,1\nt2,,B,2\nt2,09:05:00,C,3\nt3,09:00:00,A,1\n";
        let times = read_stop_times(CsvScanner::new(text.as_bytes()).unwrap(), |id| Some(Arc::from(id)));
        let arrivals = times.unwrap().unwrap().arrivals;
        assert_eq!(arrivals.offsets, [0, NO_TIME, 300, 0]);
        assert_eq!(arrivals.get(1).iter().collect::<Vec<_>>(), [Some(32_400), None, Some(32_700)]);
        assert_eq!((arrivals.get(2).first(), arrivals.get(2).last()), (Some(32_400), Some(32_400)));
    }

    #[test]
    fn stop_times_are_grouped_and_ordered() {
        let text = "trip_id,arrival_time,departure_time,stop_id,stop_sequence\n\
            t1,08:10:00,08:10:00,B,2\nt2,25:10:00,25:10:00,A,1\nt1,08:00:00,08:01:00,A,1\nx,08:00:00,08:00:00,A,1\n";
        let times = read_stop_times(CsvScanner::new(text.as_bytes()).unwrap(), |id| (id != "x").then(|| Arc::from(id)));
        let times = times.unwrap().unwrap();
        assert_eq!(times.starts, [0, 2, 3]);
        assert_eq!(times.stop_sequences, [1, 2, 1]);
        assert_eq!(times.arrivals.get(0).iter().collect::<Vec<_>>(), [Some(28_800), Some(29_400)]);
        assert_eq!(times.trip_departures, [Some(28_860), Some(90_600)]);
        assert_eq!(times.trip_arrivals, [Some(29_400), Some(90_600)]);
        assert_eq!(parse_service_time("7:04"), Some(25_440));
        assert_eq!(parse_service_time(""), None);
    }
}

//! Static GTFS: reading of the archives, calendars, and refresh of the resource.
//!
//! Each producer only keeps what it needs of a GTFS, in its own model. This module spares it the rest.

use std::{
    collections::{HashMap, HashSet},
    fs::File,
    io::{BufReader, Read, Seek, SeekFrom, Write},
    str::FromStr,
    sync::{Arc, Mutex},
    time::Duration,
};

use anyhow::{Context, Result, anyhow, ensure};
use csv::{ByteRecord, StringRecord};
use jiff::{ToSpan, ZonedDateTime, civil::Date, tz::TimeZone};
use reqwest::{Client, Response};
use zip::{ZipArchive, result::ZipError};

use crate::{
    http::{send, signature_of},
    runtime::compute,
};

// --- Archive

/// The files of a GTFS. They are decompressed as they are read, and never held as a whole.
pub struct Archive<R = File>(ZipArchive<R>);

impl<R: Read + Seek> Archive<R> {
    pub fn new(archive: R) -> Result<Self> {
        Ok(Self(ZipArchive::new(archive).context("Invalid GTFS archive")?))
    }

    /// Calls `on_row` with the required then the optional columns of each row. A value missing from a row is empty; that
    /// of an optional column that does not exist is `None`. Fails without the file, or one of its required columns.
    pub fn read<const REQUIRED: usize, const OPTIONAL: usize>(
        &mut self,
        name: &str,
        required: [&str; REQUIRED],
        optional: [&str; OPTIONAL],
        on_row: impl FnMut([&str; REQUIRED], [Option<&str>; OPTIONAL]) -> Result<()>,
    ) -> Result<()> {
        ensure!(self.read_optional(name, required, optional, on_row)?, "{name} is missing");
        Ok(())
    }

    /// Same as [`Self::read`], except that it returns `false` if the file does not exist.
    pub fn read_optional<const REQUIRED: usize, const OPTIONAL: usize>(
        &mut self,
        name: &str,
        required: [&str; REQUIRED],
        optional: [&str; OPTIONAL],
        mut on_row: impl FnMut([&str; REQUIRED], [Option<&str>; OPTIONAL]) -> Result<()>,
    ) -> Result<bool> {
        let path =
            if self.0.index_for_name(name).is_some() { Some(name.to_owned()) } else { self.find_in_folder(name) };
        let file = match self.0.by_name(path.as_deref().unwrap_or(name)) {
            Ok(file) => file,
            Err(ZipError::FileNotFound) => return Ok(false),
            Err(error) => return Err(error).with_context(|| format!("Unable to read {name}")),
        };
        // The reader skips the byte order mark by itself
        let mut reader = csv::ReaderBuilder::new().flexible(true).buffer_capacity(1 << 16).from_reader(file);

        let headers = reader.byte_headers().with_context(|| format!("Unable to read {name}"))?;
        let index_of = |column: &str| headers.iter().position(|header| header.trim_ascii() == column.as_bytes());
        let optional = optional.map(index_of);
        let mut indices = [0; REQUIRED];
        for (index, column) in indices.iter_mut().zip(required) {
            *index = index_of(column).with_context(|| format!("{name} has no column {column}"))?;
        }

        // The same record serves for every row: reading does not allocate
        let mut record = ByteRecord::new();
        while reader.read_byte_record(&mut record).with_context(|| format!("Unable to read {name}"))? {
            let row = StringRecord::from_byte_record_lossy(record);
            let field = |index: usize| row.get(index).unwrap_or_default();
            on_row(indices.map(field), optional.map(|index| index.map(field)))
                .with_context(|| format!("Invalid record in {name}: {row:?}"))?;
            record = row.into_byte_record();
        }
        Ok(true)
    }

    /// Files belong to the root of the archive, but some publishers put them all in a folder.
    fn find_in_folder(&self, name: &str) -> Option<String> {
        let paths = self.0.file_names().filter_map(|path| Some(path.ok()?.into_owned()));
        paths.filter(|path| path.rsplit('/').next() == Some(name)).min_by_key(|path| path.matches('/').count())
    }
}

/// Parses `H:MM:SS` or `H:MM`, where hours may exceed 23, to seconds.
pub fn parse_time(input: &str) -> Result<i32> {
    let parse = || {
        let mut parts = input.split(':').map(|part| part.trim().parse::<u16>().ok());
        let (hours, minutes, seconds) = (parts.next()??, parts.next()??, parts.next().unwrap_or(Some(0))?);
        let valid = parts.next().is_none() && minutes < 60 && seconds < 60;
        valid.then_some(i32::from(hours) * 3600 + i32::from(minutes) * 60 + i32::from(seconds))
    };
    parse().ok_or_else(|| anyhow!("Invalid time '{input}'"))
}

/// Parses `YYYYMMDD`.
pub fn parse_date(input: &str) -> Result<Date> {
    let parse = || {
        let digits = input.len() == 8 && input.bytes().all(|byte| byte.is_ascii_digit());
        let number: i32 = digits.then(|| input.parse().ok())??;
        Date::new((number / 10_000) as i16, (number / 100 % 100) as i8, (number % 100) as i8).ok()
    };
    parse().ok_or_else(|| anyhow!("Invalid date '{input}'"))
}

/// Parses a number, such as a sequence.
pub fn parse_number<T: FromStr>(input: &str) -> Result<T> {
    input.trim().parse().map_err(|_| anyhow!("Invalid number '{input}'"))
}

/// Parses a `direction_id`, which is outbound unless told otherwise.
pub fn parse_direction(input: Option<&str>) -> Result<u32> {
    input.filter(|input| !input.trim().is_empty()).map_or(Ok(0), parse_number)
}

/// Formats as `YYYYMMDD`.
pub fn format_date(date: Date) -> String {
    format!("{:04}{:02}{:02}", date.year(), date.month(), date.day())
}

/// Shares the ids that come back many times.
#[derive(Default)]
pub struct Interner(HashSet<Arc<str>>);

impl Interner {
    pub fn intern(&mut self, id: &str) -> Arc<str> {
        match self.0.get(id) {
            Some(id) => id.clone(),
            None => {
                let id: Arc<str> = id.into();
                self.0.insert(id.clone());
                id
            }
        }
    }
}

// --- Services

/// Days of operation of the services, by id.
#[derive(Default)]
pub struct Services(HashMap<Box<str>, Arc<Service>>);

#[derive(Default)]
pub struct Service {
    calendar: Option<Calendar>,
    /// Whether the service operates on a date, whatever its calendar. Sorted by date.
    exceptions: Vec<(Date, bool)>,
}

struct Calendar {
    /// Monday first.
    days: [bool; 7],
    /// Inclusive.
    start_date: Date,
    end_date: Date,
}

impl Service {
    pub fn operates_on(&self, date: Date) -> bool {
        if let Ok(index) = self.exceptions.binary_search_by_key(&date, |(date, _)| *date) {
            return self.exceptions[index].1;
        }
        self.calendar.as_ref().is_some_and(|calendar| {
            (calendar.start_date..=calendar.end_date).contains(&date)
                && calendar.days[date.weekday().to_monday_zero_offset() as usize]
        })
    }
}

impl Services {
    /// Reads the calendars of the services that `keeps` selects. Either file may be missing.
    pub fn import(archive: &mut Archive<impl Read + Seek>, keeps: impl Fn(&str) -> bool) -> Result<Self> {
        let mut services: HashMap<Box<str>, Service> = HashMap::new();

        let columns = ["service_id", "monday", "tuesday", "wednesday", "thursday", "friday", "saturday", "sunday"];
        let bounds = ["start_date", "end_date"];
        archive.read_optional("calendar.txt", columns, bounds, |[id, days @ ..], [start_date, end_date]| {
            if keeps(id) {
                let bound = |date: Option<&str>, default| match date {
                    None | Some("") => Ok(default),
                    Some(date) => parse_date(date),
                };
                let calendar = Calendar {
                    days: days.map(|day| day.trim() == "1"),
                    start_date: bound(start_date, Date::MIN)?,
                    end_date: bound(end_date, Date::MAX)?,
                };
                services.entry(id.into()).or_default().calendar = Some(calendar);
            }
            Ok(())
        })?;

        let columns = ["service_id", "date", "exception_type"];
        archive.read_optional("calendar_dates.txt", columns, [], |[id, date, exception_type], []| {
            if keeps(id) {
                let exception = (parse_date(date)?, exception_type.trim() == "1");
                match services.get_mut(id) {
                    Some(service) => service.exceptions.push(exception),
                    None => {
                        services.insert(id.into(), Service { calendar: None, exceptions: vec![exception] });
                    }
                }
            }
            Ok(())
        })?;

        let finish = |(id, mut service): (Box<str>, Service)| {
            // Should a date be both included and excluded, the service operates
            service.exceptions.sort_by_key(|&(date, operates)| (date, !operates));
            service.exceptions.dedup_by_key(|(date, _)| *date);
            service.exceptions.shrink_to_fit();
            (id, Arc::new(service))
        };
        Ok(Self(services.into_iter().map(finish).collect()))
    }

    pub fn get(&self, id: &str) -> Option<&Arc<Service>> {
        self.0.get(id)
    }
}

/// Hour at which a new service day starts.
const SERVICE_DAY_START: i8 = 3;

pub fn service_day(now: &ZonedDateTime) -> Date {
    let today = now.date();
    if now.hour() < SERVICE_DAY_START { today.saturating_sub(1.day()) } else { today }
}

/// Reference instant of a service day (noon minus 12 hours), in seconds since the epoch.
pub fn service_base(date: Date, timezone: &TimeZone) -> i64 {
    let noon =
        date.at(12, 0, 0, 0).to_zoned_datetime(timezone.clone()).expect("service days are within the supported range");
    noon.timestamp().as_second() - 12 * 3600
}

// --- Resource

const CHECK_INTERVAL: Duration = Duration::from_secs(5 * 60);
const CHECK_TIMEOUT: Duration = Duration::from_secs(30);
const DOWNLOAD_TIMEOUT: Duration = Duration::from_secs(120);

/// A GTFS published at some URL, imported as `T` and kept up to date.
pub struct Resource<T> {
    client: Client,
    url: String,
    import: Box<dyn Fn(Archive<BufReader<File>>) -> Result<T> + Send + Sync>,
    state: Mutex<State<T>>,
}

struct State<T> {
    gtfs: Arc<T>,
    signature: Option<String>,
}

impl<T: Send + Sync + 'static> Resource<T> {
    /// Loads the resource. `import` is given its archive, now and each time a new version is published.
    pub async fn load(
        client: Client,
        url: impl Into<String>,
        import: impl Fn(Archive<BufReader<File>>) -> Result<T> + Clone + Send + Sync + 'static,
    ) -> Result<Arc<Self>> {
        let url = url.into();
        let state = Mutex::new(load(&client, &url, import.clone()).await?);
        Ok(Arc::new(Self { client, url, import: Box::new(import), state }))
    }

    pub fn current(&self) -> Arc<T> {
        self.state.lock().unwrap().gtfs.clone()
    }

    /// Reloads the resource whenever its published version changes, forever.
    pub async fn keep_fresh(self: Arc<Self>) {
        loop {
            tokio::time::sleep(CHECK_INTERVAL).await;
            if let Err(error) = self.clone().refresh().await {
                eprintln!("✘ GTFS update routine failed: {error:#}");
            }
        }
    }

    async fn refresh(self: Arc<Self>) -> Result<()> {
        let signature = fetch_signature(&self.client, &self.url).await?;
        if signature == self.state.lock().unwrap().signature {
            return Ok(());
        }

        println!("➔ GTFS resource is stale, requesting update.");
        let resource = self.clone();
        let state = load(&self.client, &self.url, move |archive| (resource.import)(archive)).await?;
        *self.state.lock().unwrap() = state;
        Ok(())
    }
}

async fn load<T: Send + 'static>(
    client: &Client,
    url: &str,
    import: impl FnOnce(Archive<BufReader<File>>) -> Result<T> + Send + 'static,
) -> Result<State<T>> {
    println!("➔ Loading GTFS resource at '{url}'.");
    let load = async {
        let (archive, signature) = download(client, url).await?;
        let gtfs = Arc::new(compute(move || import(Archive::from_file(archive)?)).await?);
        Ok::<_, anyhow::Error>(State { gtfs, signature })
    };
    let state = load.await.context("Failed to load GTFS resource")?;
    println!("✓ Successfully loaded resource!");
    Ok(state)
}

/// Published version of the resource at `url`, if it tells it.
pub async fn fetch_signature(client: &Client, url: &str) -> Result<Option<String>> {
    Ok(signature_of(send(client.head(url), CHECK_TIMEOUT).await?.headers()))
}

/// Downloads an archive to an unnamed temporary file, so that it is not held in memory. Also returns its version.
pub async fn download(client: &Client, url: &str) -> Result<(File, Option<String>)> {
    let response = send(client.get(url), DOWNLOAD_TIMEOUT).await?;
    let signature = signature_of(response.headers());
    Ok((save(response).await?, signature))
}

/// Saves a response to an unnamed temporary file.
pub async fn save(mut response: Response) -> Result<File> {
    let mut file = tempfile::tempfile().context("Unable to create a temporary file")?;
    while let Some(chunk) = response.chunk().await? {
        file.write_all(&chunk)?;
    }
    file.seek(SeekFrom::Start(0))?;
    Ok(file)
}

impl Archive<BufReader<File>> {
    pub fn from_file(file: File) -> Result<Self> {
        Self::new(BufReader::new(file))
    }
}

/// Builds archives for the tests.
#[doc(hidden)]
pub mod testing {
    use std::io::{Cursor, Write};

    use zip::{CompressionMethod, ZipWriter, write::SimpleFileOptions};

    use super::Archive;

    pub fn archive(files: &[(&str, &str)]) -> Archive<Cursor<Vec<u8>>> {
        let mut zip = ZipWriter::new(Cursor::new(Vec::new()));
        let options = SimpleFileOptions::default().compression_method(CompressionMethod::Stored);
        for (name, content) in files {
            zip.start_file(*name, options).unwrap();
            zip.write_all(content.as_bytes()).unwrap();
        }
        Archive::new(zip.finish().unwrap()).unwrap()
    }
}

#[cfg(test)]
mod tests {
    use jiff::civil::date;

    use super::{testing::archive, *};

    #[test]
    fn reads_rows_whatever_the_columns() {
        let mut archive = archive(&[
            ("a.txt", "\u{feff}id,name,code\r\n1,\"Gare, quai \"\"A\"\"\",x\r\n\r\n2\r\n"),
            ("b.txt", "id\n1\n"),
        ]);
        let mut rows = Vec::new();
        archive
            .read("a.txt", ["name", "id"], ["code", "none"], |[name, id], [code, none]| {
                rows.push((id.to_owned(), name.to_owned(), code.map(str::to_owned), none.map(str::to_owned)));
                Ok(())
            })
            .unwrap();
        assert_eq!(
            rows,
            [
                ("1".into(), "Gare, quai \"A\"".into(), Some("x".into()), None),
                ("2".into(), String::new(), Some(String::new()), None)
            ]
        );

        assert!(!archive.read_optional("c.txt", ["id"], [], |_, []| Ok(())).unwrap());
        assert!(archive.read("c.txt", ["id"], [], |_, []| Ok(())).is_err());
        assert!(archive.read("b.txt", ["name"], [], |_, []| Ok(())).is_err());
        assert!(archive.read("b.txt", ["id"], [], |_, []| Err(anyhow!("no"))).is_err());
    }

    #[test]
    fn parses_times_and_dates() {
        assert_eq!(parse_time("8:05:30").unwrap(), 8 * 3600 + 5 * 60 + 30);
        assert_eq!(parse_time(" 25:10").unwrap(), 25 * 3600 + 600);
        for time in ["", "8", "8:60:00", "a:b:c", "-1:00:00", "1:2:3:4"] {
            assert!(parse_time(time).is_err(), "{time}");
        }

        assert_eq!(parse_date("20261221").unwrap(), date(2026, 12, 21));
        assert_eq!(format_date(date(2026, 1, 2)), "20260102");
        for date in ["", "20261321", "2026122", "+2026122"] {
            assert!(parse_date(date).is_err(), "{date}");
        }
    }

    #[test]
    fn services_follow_calendar_and_exceptions() {
        let calendar = "service_id,monday,tuesday,wednesday,thursday,friday,saturday,sunday,start_date,end_date\n\
                        S,1,1,1,1,1,0,0,20261201,20261231\nX,1,1,1,1,1,1,1,20261201,20261231\n";
        let calendar_dates = "service_id,date,exception_type\nS,20261226,1\nS,20261225,2\nE,20261225,1\n";
        let mut archive = archive(&[("calendar.txt", calendar), ("calendar_dates.txt", calendar_dates)]);
        let services = Services::import(&mut archive, |id| id != "X").unwrap();

        let operating = |date| {
            let mut ids = vec!["S", "E"];
            ids.retain(|id| services.get(id).unwrap().operates_on(date));
            ids
        };
        assert_eq!(operating(date(2026, 12, 24)), ["S"]);
        assert_eq!(operating(date(2026, 12, 25)), ["E"]); // excluded Friday
        assert_eq!(operating(date(2026, 12, 26)), ["S"]); // included Saturday
        assert!(operating(date(2026, 12, 27)).is_empty()); // Sunday
        assert!(operating(date(2027, 1, 4)).is_empty()); // out of range
        assert!(services.get("X").is_none());
    }

    #[test]
    fn service_days_start_at_three() {
        let at = |hour, minute| date(2026, 12, 21).at(hour, minute, 0, 0).in_tz("Europe/Paris").unwrap();
        assert_eq!(service_day(&at(2, 59)), date(2026, 12, 20));
        assert_eq!(service_day(&at(3, 0)), date(2026, 12, 21));
    }

    #[test]
    fn service_base_accounts_for_clock_changes() {
        let paris = TimeZone::get("Europe/Paris").unwrap();
        let midnight =
            |date: Date| date.at(0, 0, 0, 0).to_zoned_datetime(paris.clone()).unwrap().timestamp().as_second();
        let regular = date(2026, 12, 21);
        assert_eq!(service_base(regular, &paris), midnight(regular));
        let spring = date(2026, 3, 29);
        assert_eq!(service_base(spring, &paris), midnight(spring) - 3600);
    }
}

//! Les heures du réseau : celles de Paris, quel que soit le fuseau du serveur.

use std::sync::LazyLock;

use jiff::civil::{Date, DateTime, Time};
use jiff::tz::TimeZone;
use jiff::{Span, Timestamp, ZonedDateTime};

pub static PARIS: LazyLock<TimeZone> =
    LazyLock::new(|| TimeZone::get("Europe/Paris").expect("la base des fuseaux est embarquée"));

pub fn now_seconds() -> i64 {
    Timestamp::now().as_second()
}

pub fn now_millis() -> i64 {
    Timestamp::now().as_millisecond()
}

/// L'instant, à l'heure du réseau.
pub fn local(seconds: i64) -> ZonedDateTime {
    Timestamp::from_second(seconds).unwrap_or(Timestamp::UNIX_EPOCH).to_zoned_datetime(PARIS.clone())
}

pub fn local_date(seconds: i64) -> Date {
    local(seconds).date()
}

pub fn today() -> Date {
    local_date(now_seconds())
}

pub fn add_days(date: Date, days: i64) -> Date {
    date.saturating_add(Span::new().days(days))
}

/// L'instant d'une date et d'une heure locales, en secondes epoch.
pub fn epoch_of(date: Date, time: Time) -> Option<i64> {
    DateTime::from_parts(date, time).to_zoned_datetime(PARIS.clone()).ok().map(|zoned| zoned.timestamp().as_second())
}

/// Le premier instant du jour, en secondes epoch.
pub fn midnight_of(date: Date) -> i64 {
    epoch_of(date, Time::midnight()).unwrap_or(0)
}

/// La date au format du GTFS, « 20261130 ».
pub fn gtfs_date(date: Date) -> String {
    format!("{:04}{:02}{:02}", date.year(), date.month(), date.day())
}

/// La date d'un « 20261130 ».
pub fn parse_gtfs_date(text: &str) -> Option<Date> {
    if text.len() != 8 || !text.bytes().all(|byte| byte.is_ascii_digit()) {
        return None;
    }
    Date::new(text[..4].parse().ok()?, text[4..6].parse().ok()?, text[6..].parse().ok()?).ok()
}

/// La date d'un « 2026-11-30 ».
pub fn parse_date(text: &str) -> Option<Date> {
    let bytes = text.as_bytes();
    if bytes.len() != 10 || bytes[4] != b'-' || bytes[7] != b'-' || !text.is_ascii() {
        return None;
    }
    parse_gtfs_date(&text.replace('-', ""))
}

/// L'heure d'un « 14:03 » ou d'un « 14:03:27 ».
pub fn parse_time(text: &str) -> Option<Time> {
    let mut parts = text.split(':').map(|part| {
        if part.len() == 2 && part.bytes().all(|byte| byte.is_ascii_digit()) { part.parse::<i8>().ok() } else { None }
    });
    let (hour, minute) = (parts.next()??, parts.next()??);
    let second = match parts.next() {
        None => 0,
        Some(second) => second?,
    };
    if parts.next().is_some() { None } else { Time::new(hour, minute, second, 0).ok() }
}

/// L'instant d'un « 2026-11-30T14:03 » local, en secondes epoch.
pub fn parse_date_time(text: &str) -> Option<i64> {
    let (date, time) = text.split_once(['T', ' '])?;
    let time = time.split('.').next()?;
    epoch_of(parse_date(date)?, parse_time(time)?)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn local_times_follow_daylight_saving() {
        assert_eq!(parse_date_time("2026-09-05T07:56:53"), Some(1_788_587_813));
        assert_eq!(midnight_of(parse_date("2026-12-22").unwrap()), 1_797_894_000);
        let change = parse_date("2026-10-25").unwrap();
        assert_eq!(midnight_of(add_days(change, 1)) - midnight_of(change), 25 * 3600);
        assert_eq!(parse_date("2026-02-30"), None);
        assert_eq!(parse_time("24:00"), None);
    }
}

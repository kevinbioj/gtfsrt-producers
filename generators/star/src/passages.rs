use std::time::Duration;

use anyhow::Result;
use gtfsrt_common::{http::send, runtime::now};
use jiff::{
    Timestamp, ToSpan,
    civil::{DateTime, Time},
    tz::TimeZone,
};
use serde::Deserialize;

const URL: &str = "https://data.explore.star.fr/api/explore/v2.1/catalog/datasets/tco-metro-circulation-deux-prochains-passages-tr/exports/json";
const TIMEOUT: Duration = Duration::from_secs(10);
const MAX_PASSAGE_AGE: i64 = 3 * 60;
pub const MAX_PASSAGE_LEAD: i64 = 40 * 60;
const MIN_HEADWAY: i64 = 30;

#[derive(Deserialize)]
struct Row {
    idligne: String,
    sens: u32,
    idarret: String,
    arriveefirsttrain: Option<String>,
    departfirsttrain: Option<String>,
    idfirsttrain: Option<u32>,
    arriveesecondtrain: Option<String>,
    departsecondtrain: Option<String>,
    heureextraction: Option<String>,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Timing {
    pub arrival: i64,
    pub departure: i64,
}

#[derive(Clone, Copy, Debug)]
pub struct Passage {
    pub timing: Timing,
    pub train: Option<u32>,
}

pub struct Platform {
    pub line: String,
    pub direction_id: u32,
    pub stop: String,
    pub passages: Vec<Passage>,
}

pub struct Reading {
    pub extracted_at: i64,
    pub platforms: Vec<Platform>,
}

pub async fn fetch(client: &reqwest::Client, timezone: &TimeZone) -> Result<Option<Reading>> {
    let body = send(client.get(URL), TIMEOUT).await?.bytes().await?;
    parse(&body, now(), timezone)
}

pub fn parse(body: &[u8], now: i64, timezone: &TimeZone) -> Result<Option<Reading>> {
    let rows: Vec<Row> = serde_json::from_slice(body)?;
    let extracted_at = rows.iter().filter_map(|row| extraction(row.heureextraction.as_deref()?, now, timezone)).max();
    Ok(extracted_at.map(|extracted_at| Reading {
        extracted_at,
        platforms: rows.into_iter().map(|row| platform(row, extracted_at, timezone)).collect(),
    }))
}

fn platform(row: Row, extracted_at: i64, timezone: &TimeZone) -> Platform {
    let timing = |arrival: &Option<String>, departure: &Option<String>| {
        let departure = timestamp(departure.as_deref(), timezone);
        let arrival = timestamp(arrival.as_deref(), timezone).or(departure)?;
        (extracted_at - MAX_PASSAGE_AGE..=extracted_at + MAX_PASSAGE_LEAD)
            .contains(&arrival)
            .then_some(Timing { arrival, departure: departure.unwrap_or(arrival).max(arrival) })
    };
    let first = timing(&row.arriveefirsttrain, &row.departfirsttrain);
    let second = timing(&row.arriveesecondtrain, &row.departsecondtrain)
        .filter(|second| first.is_none_or(|first| second.arrival - first.arrival >= MIN_HEADWAY));
    let first = first.map(|timing| Passage { timing, train: row.idfirsttrain });
    let second = second.map(|timing| Passage { timing, train: None });
    Platform {
        line: row.idligne,
        direction_id: row.sens,
        stop: row.idarret,
        passages: first.into_iter().chain(second).collect(),
    }
}

fn timestamp(value: Option<&str>, timezone: &TimeZone) -> Option<i64> {
    let datetime: DateTime = value?.parse().ok()?;
    Some(datetime.to_zoned_datetime(timezone.clone()).ok()?.timestamp().as_second())
}

fn extraction(value: &str, now: i64, timezone: &TimeZone) -> Option<i64> {
    let time: Time = value.parse().ok()?;
    let today = Timestamp::from_second(now).ok()?.to_zoned_datetime(timezone.clone()).date();
    [today.saturating_sub(1.day()), today, today.saturating_add(1.day())]
        .into_iter()
        .filter_map(|date| {
            Some(date.to_datetime(time).to_zoned_datetime(timezone.clone()).ok()?.timestamp().as_second())
        })
        .min_by_key(|at| (at - now).abs())
}

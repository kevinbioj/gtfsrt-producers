//! Journées de service : leur date, et leur minuit.

use std::sync::LazyLock;

use gtfsrt_common::gtfs::format_date;
use jiff::{Timestamp, ToSpan, civil::Date, tz::TimeZone};

use crate::config::{NIGHT_SERVICE_CUTOFF_HOUR, TIME_ZONE};

static ZONE: LazyLock<TimeZone> = LazyLock::new(|| TimeZone::get(TIME_ZONE).expect("the tz database is bundled"));

/// Une journée de service : sa date au format GTFS (`AAAAMMJJ`) et son minuit, en secondes epoch.
#[derive(Clone, Debug, PartialEq)]
pub struct ServiceDate {
    pub date: String,
    pub midnight: i64,
}

impl ServiceDate {
    /// Le minuit est celui du calendrier et non un multiple de 86 400 s : les jours de changement d'heure ne durent pas
    /// vingt-quatre heures, et toutes leurs courses seraient décalées d'une heure.
    fn new(date: Date) -> Self {
        let midnight = date.to_zoned_datetime(ZONE.clone()).expect("service dates are within range");
        Self { date: format_date(date), midnight: midnight.timestamp().as_second() }
    }

    /// La journée dont relève un instant, pour une course que le GTFS ne connaît pas : sa date locale, ou la veille
    /// lorsqu'il tombe avant [`NIGHT_SERVICE_CUTOFF_HOUR`].
    pub fn containing(epoch: i64) -> Self {
        let local = to_timestamp(epoch).to_zoned_datetime(ZONE.clone());
        let date = local.date();
        Self::new(if local.hour() < NIGHT_SERVICE_CUTOFF_HOUR { date.saturating_sub(1.day()) } else { date })
    }
}

/// Une journée de service candidate.
pub struct ServiceDay {
    pub date: ServiceDate,
    pub day: Date,
}

/// Les journées de service voisines de celle de `now`, aux décalages demandés.
pub fn service_days(now: i64, offsets: &[i64]) -> Vec<ServiceDay> {
    let today = to_timestamp(now).to_zoned_datetime(ZONE.clone()).date();

    offsets
        .iter()
        .map(|&offset| {
            let day = today.saturating_add(offset.days());
            ServiceDay { date: ServiceDate::new(day), day }
        })
        .collect()
}

pub fn to_timestamp(epoch: i64) -> Timestamp {
    Timestamp::from_second(epoch).unwrap_or(Timestamp::UNIX_EPOCH)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn at(local: &str) -> i64 {
        format!("{local}[Europe/Paris]").parse::<jiff::ZonedDateTime>().unwrap().timestamp().as_second()
    }

    #[test]
    fn night_trips_belong_to_the_day_before() {
        assert_eq!(ServiceDate::containing(at("2026-12-22T03:59:59")).date, "20261221");
        assert_eq!(ServiceDate::containing(at("2026-12-22T04:00:00")).date, "20261222");
    }

    #[test]
    fn midnights_follow_clock_changes() {
        // Passage à l'heure d'hiver dans la nuit du 24 au 25 octobre 2026.
        let days = service_days(at("2026-10-25T12:00:00"), &[0, -1, 1]);
        let midnights: Vec<_> = days.iter().map(|day| day.date.midnight).collect();
        assert_eq!(midnights[0], at("2026-10-25T00:00:00"));
        assert_eq!(midnights[0] - midnights[1], 24 * 3600);
        assert_eq!(midnights[2] - midnights[0], 25 * 3600);
    }
}

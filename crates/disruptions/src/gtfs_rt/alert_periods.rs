//! Les périodes d'une info trafic : ce qu'elles couvrent, et ce qu'on en publie. Les instants y sont en
//! secondes epoch.

use gtfsrt_common::gtfs_rt::{Alert, TimeRange};
use jiff::civil::Date;

use crate::ai::analyze_alert::{AlertPeriod, DailyWindow};
use crate::utils::memoize::Memo;
use crate::utils::time::{add_days, epoch_of, local_date, midnight_of, parse_date, parse_date_time, parse_time};

/// Une alerte peut porter plusieurs plages de dates disjointes (« du 17 au 21 et les 24 et 25 août ») :
/// elle est active dès que l'une d'elles l'est. Aucune période = aucune borne connue, donc toujours active.
pub fn is_active(periods: &[AlertPeriod], now: i64) -> bool {
    periods.is_empty() || periods.iter().any(|period| is_period_active(period, now))
}

/// Toutes les périodes sont-elles closes ? Une période sans fin ne l'est jamais, et aucune période du
/// tout veut dire « sans borne » : ce n'est pas fini non plus.
pub fn has_ended(periods: &[AlertPeriod], now: i64) -> bool {
    !periods.is_empty() && periods.iter().all(|period| envelope_end(period).is_some_and(|end| now >= end))
}

/// La fin de la dernière période, exclue. `None` quand rien ne borne la fin : une période ouverte, ou
/// aucune période du tout — c'est « sans borne », comme pour [`has_ended`].
pub fn last_period_end(periods: &[AlertPeriod]) -> Option<i64> {
    let ends: Option<Vec<i64>> = periods.iter().map(envelope_end).collect();
    ends?.into_iter().max()
}

/// Le premier début des périodes. `None` si l'une n'en a pas : la perturbation est déjà en cours, et
/// rien ne dit depuis quand.
fn first_period_start(periods: &[AlertPeriod]) -> Option<i64> {
    let starts: Option<Vec<i64>> = periods.iter().map(period_start).collect();
    starts?.into_iter().min()
}

/// Deux listes de périodes ont-elles un instant en commun ? Chaque période se prend de sa borne de
/// début à sa borne de fin, tranche horaire comprise : c'est l'enveloppe qui compte ici. Aucune
/// période du tout veut dire « sans borne », et croise donc tout.
pub fn periods_overlap(a: &[AlertPeriod], b: &[AlertPeriod]) -> bool {
    let spans = |periods: &[AlertPeriod]| -> Vec<Span> {
        if periods.is_empty() {
            return vec![Span::default()];
        }
        periods.iter().map(|period| Span { start: period_start(period), end: envelope_end(period) }).collect()
    };
    let before = |from: Option<i64>, until: Option<i64>| from.zip(until).is_none_or(|(from, until)| from < until);

    let others = spans(b);
    spans(a).iter().any(|x| others.iter().any(|y| before(x.start, y.end) && before(y.start, x.end)))
}

/// Un intervalle en secondes epoch, fin exclue ; `None` pour une borne ouverte.
#[derive(Clone, Copy, Debug, Default, PartialEq)]
struct Span {
    start: Option<i64>,
    end: Option<i64>,
}

impl Span {
    /// Une borne à 0 ne dit rien : c'est ainsi que certains producteurs écrivent une borne ouverte.
    fn of(range: &TimeRange) -> Self {
        let bound = |bound: Option<u64>| bound.filter(|bound| *bound != 0).map(|bound| bound as i64);
        Self { start: bound(range.start), end: bound(range.end) }
    }
}

impl From<Span> for TimeRange {
    fn from(Span { start, end }: Span) -> Self {
        Self { start: start.map(|start| start as u64), end: end.map(|end| end as u64) }
    }
}

/// Les périodes d'une alerte telles qu'elles se publient.
#[derive(Clone, Debug, PartialEq)]
pub struct PublishedPeriods {
    pub active_period: Vec<TimeRange>,
    pub communication_period: Vec<TimeRange>,
    pub impact_period: Vec<TimeRange>,
}

impl PublishedPeriods {
    pub fn apply(self, alert: &mut Alert) {
        alert.active_period = self.active_period;
        alert.communication_period = self.communication_period;
        alert.impact_period = self.impact_period;
    }
}

/// Les périodes de communication et d'impact d'une alerte telles qu'elles se republient, tirées des
/// périodes que l'analyse lit dans son texte — ou de celles qu'on y a saisies à la place (cf.
/// `AlertSettings`) — et de la période de communication que donne le flux amont.
///
/// Faute de période d'impact — alerte pas encore analysée (`None`), aucune période lue, ou aucune qui
/// tienne dans la communication —, l'impact est la communication reçue : la perturbation dure, à ce
/// qu'on en sait, tant que le flux amont la publie.
///
/// La période active, dépréciée et gardée pour la rétrocompatibilité, suit la communication : la spec
/// les définit toutes deux comme le moment où l'alerte s'affiche, et c'est bien ainsi que le flux amont
/// remplit la sienne. Un lecteur qui ignore la communication montre donc l'alerte aux mêmes dates.
pub fn published_periods(periods: Option<&[AlertPeriod]>, received: &[TimeRange], now: i64) -> PublishedPeriods {
    let Some(periods) = periods else {
        return PublishedPeriods {
            active_period: received.to_vec(),
            communication_period: received.to_vec(),
            impact_period: received.to_vec(),
        };
    };

    let communication_period = communication_periods(periods, received);
    let impact_period = impact_periods(periods, &communication_period, now);
    PublishedPeriods {
        active_period: communication_period.clone(),
        communication_period,
        impact_period: if impact_period.is_empty() { received.to_vec() } else { impact_period },
    }
}

/// Les périodes d'une info trafic créée à la main, telles qu'elles se publient. Elle s'affiche tant
/// qu'elle est publiée : la communication — et la période active, qui la suit (cf. `published_periods`) —
/// part de sa publication, et finit à sa dépublication programmée s'il y en a une, sans fin sinon : les
/// consommateurs la retirent d'eux-mêmes à l'échéance. Ses périodes saisies ne disent que l'impact,
/// rogné sur rien : la perturbation peut avoir commencé avant qu'on ne la publie. Sans période saisie, le
/// champ est absent — elle a cours tout le temps qu'elle s'affiche.
pub fn custom_published_periods(
    periods: &[AlertPeriod],
    published_at: i64,
    unpublish_at: Option<i64>,
    now: i64,
) -> PublishedPeriods {
    let communication_period = vec![Span { start: Some(published_at), end: unpublish_at }.into()];
    PublishedPeriods {
        active_period: communication_period.clone(),
        communication_period,
        impact_period: impact_periods(periods, &[], now),
    }
}

/// La période de communication d'une alerte telle qu'elle se republie. Celle du flux amont est une
/// fenêtre de publication — souvent jusqu'à la fin de l'année —, et non la durée de la perturbation :
/// quand les périodes lues disent quand celle-ci finit, la communication s'arrête là ; quand elles la
/// disent ouverte (« à partir du 31/10 »), la communication l'est aussi. Son début reste celui du flux —
/// une alerte s'annonce avant la perturbation —, sauf si la perturbation commence plus tôt : le flux
/// amont ouvre souvent sa fenêtre à 00:01, et la communication remonte alors au début lu, pour que
/// l'impact, qui y tient, ne s'en trouve pas rogné d'une minute.
///
/// Aucune période lue ne dit rien de la fin : la communication reçue reste. Une fin lue qui précède le
/// début de la communication est une lecture douteuse : la communication reçue reste aussi.
pub fn communication_periods(periods: &[AlertPeriod], received: &[TimeRange]) -> Vec<TimeRange> {
    if periods.is_empty() {
        return received.to_vec();
    }

    let end = last_period_end(periods);
    let starts: Option<Vec<i64>> = received.iter().map(|range| Span::of(range).start).collect();
    let received_start = starts.and_then(|starts| starts.into_iter().min());
    let start = received_start.map(|start| first_period_start(periods).map_or(start, |read| read.min(start)));

    match (start, end) {
        (Some(start), Some(end)) if end <= start => received.to_vec(),
        (None, None) => Vec::new(),
        _ => vec![Span { start, end }.into()],
    }
}

/// La période d'impact d'une alerte, tirée des périodes lues ou saisies (cf. `published_periods`).
///
/// Une période simple donne un intervalle. Une tranche horaire donne un intervalle PAR JOUR, de la
/// veille — une tranche de nuit ouverte hier court encore — jusqu'au bout de son enveloppe, rognée
/// d'abord sur la communication. Sans fin connue d'aucun côté, les jours ne s'énumèrent pas, et c'est
/// l'enveloppe entière qui sort.
///
/// Tout est ensuite rogné sur la communication, pour que chaque intervalle d'impact tienne dans l'un
/// des siens. Comme la communication finit là où finissent les périodes lues (cf.
/// `communication_periods`), c'est surtout le début qui se rogne. Aucune période lue ne dit rien de la
/// perturbation : la liste reste vide, et le champ absent.
pub fn impact_periods(periods: &[AlertPeriod], communication: &[TimeRange], now: i64) -> Vec<TimeRange> {
    let bounds: Vec<Span> = communication.iter().map(Span::of).collect();
    let starts: Option<Vec<i64>> = bounds.iter().map(|span| span.start).collect();
    let ends: Option<Vec<i64>> = bounds.iter().map(|span| span.end).collect();
    let hull = Span {
        start: starts.and_then(|starts| starts.into_iter().min()),
        end: ends.and_then(|ends| ends.into_iter().max()),
    };
    let yesterday = add_days(local_date(now), -1);

    let mut spans: Vec<Span> = periods
        .iter()
        .flat_map(|period| match &period.daily_window {
            Some(window) => daily_spans(period, window, hull, yesterday),
            None => vec![span_of(period)],
        })
        .flat_map(|span| {
            if bounds.is_empty() {
                vec![span]
            } else {
                bounds.iter().filter_map(|bound| intersect(span, *bound)).collect()
            }
        })
        .collect();
    spans.sort_by_key(|span| span.start.unwrap_or(0));
    spans.into_iter().map(TimeRange::from).collect()
}

/// Un intervalle par jour de la tranche horaire, de `from` au bout de l'enveloppe rognée sur `hull`.
fn daily_spans(period: &AlertPeriod, window: &DailyWindow, hull: Span, from: Date) -> Vec<Span> {
    let first = [bound(&period.start).and_then(plain_date), hull.start.map(local_date)].into_iter().flatten();
    let first = first.fold(from, Date::max);
    let last = [bound(&period.end).and_then(plain_date), hull.end.map(local_date)].into_iter().flatten().min();
    let Some(last) = last else { return vec![span_of(period)] };

    let mut spans = Vec::new();
    let mut day = first;
    while day <= last {
        if let Some((start, end)) = window_on(day, window) {
            spans.push(Span { start: Some(start), end: Some(end) });
        }
        day = add_days(day, 1);
    }
    spans
}

/// La tranche horaire telle qu'elle s'ouvre ce jour-là, fin exclue.
fn window_on(day: Date, window: &DailyWindow) -> Option<(i64, i64)> {
    Some((at_time(day, &window.from)?, at_time(add_days(day, i64::from(spans_midnight(window))), &window.to)?))
}

/// `to` <= `from` → la tranche passe minuit et se termine le lendemain.
fn spans_midnight(window: &DailyWindow) -> bool {
    window.to <= window.from
}

/// L'enveloppe d'une période, tranche horaire ignorée : bornes à la journée ou à la minute.
fn span_of(period: &AlertPeriod) -> Span {
    Span { start: period_start(period), end: bound(&period.end).and_then(period_end) }
}

/// Ce que deux intervalles ont en commun, ou `None` s'ils ne se croisent pas.
fn intersect(a: Span, b: Span) -> Option<Span> {
    let start = a.start.max(b.start);
    let end = [a.end, b.end].into_iter().flatten().min();
    if start.zip(end).is_some_and(|(start, end)| start >= end) { None } else { Some(Span { start, end }) }
}

/// Une perturbation récurrente n'est active que pendant sa tranche horaire, chaque jour de l'enveloppe
/// `start`/`end` ; sinon, la période va de `start` à `end`, avec des bornes à la journée ou à la minute
/// selon ce que le texte de l'alerte précisait (cf. `AlertPeriod`).
fn is_period_active(period: &AlertPeriod, now: i64) -> bool {
    if let Some(window) = &period.daily_window {
        return is_daily_window_active(period, window, now);
    }
    let span = span_of(period);
    span.start.is_none_or(|start| now >= start) && span.end.is_none_or(|end| now < end)
}

/// Active si `now` tombe dans la tranche horaire d'un jour couvert par l'enveloppe. On teste aussi la
/// tranche ouverte la VEILLE : une tranche de nuit (« 20h > 5h ») déborde sur le lendemain matin.
fn is_daily_window_active(period: &AlertPeriod, window: &DailyWindow, now: i64) -> bool {
    let today = local_date(now);
    [today, add_days(today, -1)].into_iter().any(|day| {
        is_day_in_envelope(period, day) && window_on(day, window).is_some_and(|(from, to)| now >= from && now < to)
    })
}

/// Vrai si `day` est un jour où la tranche horaire démarre (bornes de l'enveloppe incluses).
fn is_day_in_envelope(period: &AlertPeriod, day: Date) -> bool {
    bound(&period.start).and_then(plain_date).is_none_or(|start| day >= start)
        && bound(&period.end).and_then(plain_date).is_none_or(|end| day <= end)
}

/// Une borne renseignée.
fn bound(value: &Option<String>) -> Option<&str> {
    value.as_deref().filter(|value| !value.is_empty())
}

/// Borne de début : minuit pour une date seule, l'instant exact pour un « AAAA-MM-JJTHH:MM ».
fn period_start(period: &AlertPeriod) -> Option<i64> {
    static STARTS: Memo<Option<i64>> = Memo::new(5_000);
    STARTS.get(bound(&period.start)?, |value| {
        if has_time(value) { parse_date_time(value) } else { parse_date(value).map(midnight_of) }
    })
}

/// La fin d'une période, exclue, tranche horaire comprise. Une tranche de nuit (« 21:00 → 05:00 ») qui
/// s'ouvre le dernier jour d'une fin à la journée court jusqu'au lendemain matin : c'est là que la
/// période finit, et non à minuit (cf. [`is_daily_window_active`]). `None` : la période est ouverte.
fn envelope_end(period: &AlertPeriod) -> Option<i64> {
    let end = bound(&period.end)?;
    let night = period.daily_window.as_ref().filter(|window| spans_midnight(window));
    match (night, plain_date(end)) {
        (Some(window), Some(last)) if !has_time(end) => at_time(add_days(last, 1), &window.to),
        _ => period_end(end),
    }
}

/// Borne de fin : exclusive. Une date seule couvre toute la journée, une heure précise arrête net.
fn period_end(value: &str) -> Option<i64> {
    static ENDS: Memo<Option<i64>> = Memo::new(5_000);
    ENDS.get(value, |value| {
        if has_time(value) {
            parse_date_time(value)
        } else {
            parse_date(value).map(|date| midnight_of(add_days(date, 1)))
        }
    })
}

fn has_time(value: &str) -> bool {
    value.contains('T')
}

fn at_time(day: Date, time: &str) -> Option<i64> {
    epoch_of(day, parse_time(time)?)
}

/// Partie date d'une borne, qu'elle porte ou non une heure.
fn plain_date(value: &str) -> Option<Date> {
    parse_date(value.get(..10)?)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn period(start: &str, end: &str, window: Option<(&str, &str)>) -> AlertPeriod {
        let text = |value: &str| Some(value.to_owned()).filter(|value| !value.is_empty());
        AlertPeriod {
            start: text(start),
            end: text(end),
            daily_window: window.map(|(from, to)| DailyWindow { from: from.into(), to: to.into() }),
        }
    }

    #[test]
    fn a_night_window_runs_until_the_next_morning() {
        let nights = [period("2026-07-20", "2026-07-24", Some(("20:00", "05:00")))];
        let at = |text: &str| parse_date_time(text).unwrap();
        assert!(!is_active(&nights, at("2026-07-20T04:00")));
        assert!(is_active(&nights, at("2026-07-20T20:00")));
        assert!(!is_active(&nights, at("2026-07-22T12:00")));
        assert!(is_active(&nights, at("2026-07-25T04:59")));
        assert!(!has_ended(&nights, at("2026-07-25T04:59")));
        assert!(has_ended(&nights, at("2026-07-25T05:00")));
        assert_eq!(last_period_end(&nights), Some(at("2026-07-25T05:00")));
        assert_eq!(impact_periods(&nights, &[], at("2026-07-22T12:00")).len(), 4);
    }

    #[test]
    fn communication_stops_with_the_disruption() {
        let at = |text: &str| parse_date_time(text).unwrap();
        let range = |start: &str, end: &str| TimeRange::from(Span { start: Some(at(start)), end: Some(at(end)) });
        let received = [range("2026-07-01T00:01", "2026-12-31T23:59")];
        let read = [period("2026-07-01", "2026-07-10", None)];
        let expected = range("2026-07-01T00:00", "2026-07-11T00:00");
        assert_eq!(communication_periods(&read, &received), [expected]);
        assert_eq!(communication_periods(&[], &received), received);
    }
}

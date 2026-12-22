//! Client du service SIRI de Twisto.

use anyhow::{Context, Result, bail, ensure};
use indexmap::{IndexMap, IndexSet};
use jiff::{Span, SpanTotal, Timestamp, Unit};
use quick_xml::escape::escape;
use reqwest::{Client, header};
use serde::Deserialize;
use tokio::time::Instant;
use uuid::Uuid;

use crate::config::{Config, LINES_DISCOVERY_TTL, SIRI_TIMEOUT};

/// Une course en cours, telle que la source la publie, réduite à ce qui est exploitable.
#[derive(Clone, Debug, Default)]
pub struct MonitoredJourney {
    /// Numéro de parc du véhicule, tel que la source l'écrit (« Keolis_5210 »).
    pub vehicle_id: String,
    /// Identifiant de la ligne selon la source (« 5 », « T1 », « NVCV ») : c'est lui qui porte le `route_id` du GTFS.
    pub line_ref: String,
    /// Nom commercial de la ligne, tel que la source l'affiche. Un libellé de girouette, qui ne se retrouve pas toujours
    /// dans le GTFS (« Nav » pour la ligne « NVCV »).
    pub line_name: String,
    pub direction_id: u32,
    /// Nom de la course au sens de la source (« 7308684-26HIV03-T1T2T3-Semaine-00 »).
    pub journey_name: String,
    /// Référence datée de la course, propre au SAE (« SIRI_NVP_037-VehicleJourney--14729535-LOC »).
    pub dated_journey_ref: String,
    pub origin_stop_ref: String,
    pub destination_stop_ref: String,
    pub destination_name: String,
    /// Départ théorique de la course, en secondes epoch : la clé qui la retrouve dans le GTFS.
    pub origin_aimed_departure: Option<i64>,
    /// Instant du relevé, en secondes epoch.
    pub recorded_at: i64,
    pub latitude: f64,
    pub longitude: f64,
    pub bearing: f64,
    /// Retard de la course, en secondes ; négatif pour une avance.
    pub delay: Option<i64>,
    /// Longueur du tronçon menant au prochain arrêt, en mètres, et part parcourue, en pourcentage.
    pub link_distance: Option<f64>,
    pub link_progress: Option<f64>,
    /// Le prochain arrêt en tête, puis les suivants.
    pub calls: Vec<MonitoredCall>,
}

/// Un arrêt annoncé par la source. Elle ne publie que le prochain et ceux qui le suivent : les arrêts déjà desservis ne
/// sont plus là.
#[derive(Clone, Debug, Default)]
pub struct MonitoredCall {
    /// Référence de l'arrêt selon la source (« HECC11 »), avant rapprochement avec le GTFS.
    pub stop_ref: String,
    /// Rang de l'arrêt dans la course RÉELLE : le `stop_sequence` du GTFS tant que les deux courses coïncident, décalé
    /// dès qu'elle dessert un arrêt de plus.
    pub order: u32,
    pub stop_name: String,
    /// Girouette annoncée à cet arrêt. La source ne la publie que pour le prochain arrêt.
    pub destination_display: String,
    /// Horaires en secondes epoch.
    pub aimed_arrival: Option<i64>,
    pub expected_arrival: Option<i64>,
    pub aimed_departure: Option<i64>,
    pub expected_departure: Option<i64>,
    /// Horaires CONSTATÉS. La source ne les publie que pour l'arrêt où se trouve le véhicule ; à un terminus, l'heure
    /// d'arrivée constatée y remplace l'heure prévue.
    pub actual_arrival: Option<i64>,
    pub actual_departure: Option<i64>,
    pub cancelled: bool,
    pub boarding: Boarding,
    /// Distance restante jusqu'à l'arrêt, en mètres.
    pub distance: Option<f64>,
    pub stops_away: Option<f64>,
    /// La source annonce le véhicule en approche de cet arrêt.
    pub approaching: bool,
    /// Vrai pour l'arrêt où la source situe le véhicule (`MonitoredCall`).
    pub current: bool,
}

#[derive(Clone, Copy, Debug, Default, PartialEq)]
pub enum Boarding {
    #[default]
    Allowed,
    Forbidden,
    /// Le véhicule traverse l'arrêt sans s'y arrêter.
    PassThrough,
}

// --- Réponses

// Les préfixes d'espaces de noms sont ignorés à la lecture. Tout y est chaîne de caractères : un `PublishedLineName`
// « 4 » n'est pas un nombre mais un nom de ligne, et une valeur illisible ne doit pas faire perdre tout le relevé.

#[derive(Deserialize)]
#[serde(rename_all = "PascalCase")]
struct Envelope {
    body: Body,
}

#[derive(Deserialize)]
#[serde(rename_all = "PascalCase")]
struct Body {
    lines_discovery_response: Option<Response<LinesDiscoveryAnswer>>,
    get_vehicle_monitoring_response: Option<Response<VehicleMonitoringAnswer>>,
}

#[derive(Deserialize)]
#[serde(rename_all = "PascalCase")]
struct Response<T> {
    answer: Option<T>,
}

#[derive(Deserialize)]
#[serde(rename_all = "PascalCase")]
struct LinesDiscoveryAnswer {
    #[serde(default)]
    annotated_line_ref: Vec<RawLine>,
}

#[derive(Deserialize)]
#[serde(rename_all = "PascalCase", default)]
#[derive(Default)]
struct RawLine {
    line_ref: String,
    monitored: String,
}

#[derive(Deserialize)]
#[serde(rename_all = "PascalCase")]
struct VehicleMonitoringAnswer {
    vehicle_monitoring_delivery: Option<VehicleMonitoringDelivery>,
}

#[derive(Deserialize)]
#[serde(rename_all = "PascalCase")]
struct VehicleMonitoringDelivery {
    #[serde(default)]
    vehicle_activity: Vec<RawActivity>,
}

#[derive(Default, Deserialize)]
#[serde(rename_all = "PascalCase", default)]
struct RawActivity {
    recorded_at_time: String,
    vehicle_monitoring_ref: String,
    progress_between_stops: RawProgress,
    monitored_vehicle_journey: Option<RawJourney>,
}

#[derive(Default, Deserialize)]
#[serde(rename_all = "PascalCase", default)]
struct RawProgress {
    link_distance: String,
    percentage: String,
}

#[derive(Default, Deserialize)]
#[serde(rename_all = "PascalCase", default)]
struct RawJourney {
    line_ref: String,
    framed_vehicle_journey_ref: RawFramedRef,
    published_line_name: String,
    direction_name: String,
    origin_ref: String,
    destination_ref: String,
    destination_name: String,
    vehicle_journey_name: String,
    origin_aimed_departure_time: String,
    vehicle_ref: String,
    vehicle_location: RawLocation,
    bearing: String,
    delay: String,
    monitored_call: Option<RawCall>,
    onward_calls: RawOnwardCalls,
}

#[derive(Default, Deserialize)]
#[serde(rename_all = "PascalCase", default)]
struct RawFramedRef {
    dated_vehicle_journey_ref: String,
}

#[derive(Default, Deserialize)]
#[serde(rename_all = "PascalCase", default)]
struct RawLocation {
    longitude: String,
    latitude: String,
}

#[derive(Default, Deserialize)]
#[serde(rename_all = "PascalCase", default)]
struct RawOnwardCalls {
    onward_call: Vec<RawCall>,
}

#[derive(Default, Deserialize)]
#[serde(rename_all = "PascalCase", default)]
struct RawCall {
    stop_point_ref: String,
    order: String,
    stop_point_name: String,
    destination_display: String,
    aimed_arrival_time: String,
    expected_arrival_time: String,
    actual_arrival_time: String,
    arrival_status: String,
    arrival_proximity_text: String,
    aimed_departure_time: String,
    expected_departure_time: String,
    actual_departure_time: String,
    departure_status: String,
    departure_boarding_activity: String,
    distance_from_stop: String,
    number_of_stops_away: String,
}

fn parse(xml: &str) -> Result<Body> {
    let envelope: Envelope = quick_xml::de::from_str(xml).context("Unexpected SIRI response")?;
    Ok(envelope.body)
}

// --- Traduction

/// Les `LineRef`, entiers, des lignes que le service annonce suivre.
fn parse_monitored_lines(xml: &str) -> Result<Vec<String>> {
    let answer = parse(xml)?.lines_discovery_response.and_then(|response| response.answer);
    let lines = answer.context("The response holds no LinesDiscoveryResponse")?.annotated_line_ref;
    let line_refs: IndexSet<String> = lines
        .into_iter()
        .filter(|line| line.monitored != "false" && !line.line_ref.is_empty())
        .map(|line| line.line_ref)
        .collect();
    ensure!(!line_refs.is_empty(), "The service monitors no line");
    Ok(line_refs.into_iter().collect())
}

/// Les courses publiables, une par véhicule : par prudence, un véhicule qui reparaîtrait ne garde que son relevé le plus
/// frais.
fn parse_vehicle_monitoring(xml: &str) -> Result<Vec<MonitoredJourney>> {
    let answer = parse(xml)?.get_vehicle_monitoring_response.and_then(|response| response.answer);
    let delivery = answer.and_then(|answer| answer.vehicle_monitoring_delivery);
    let activities = delivery.context("The response holds no VehicleMonitoringDelivery")?.vehicle_activity;

    let mut journeys: IndexMap<String, MonitoredJourney> = IndexMap::new();
    for journey in activities.into_iter().filter_map(to_journey) {
        let previous = journeys.get(&journey.vehicle_id);
        if previous.is_none_or(|previous| journey.recorded_at >= previous.recorded_at) {
            journeys.insert(journey.vehicle_id.clone(), journey);
        }
    }
    Ok(journeys.into_values().collect())
}

/// `None` pour une course sans véhicule identifié ou sans position : il n'y aurait rien à en publier.
fn to_journey(activity: RawActivity) -> Option<MonitoredJourney> {
    let journey = activity.monitored_vehicle_journey?;

    // La source porte le véhicule sur l'activité ; la course le redit parfois, et l'un ou l'autre suffit.
    let vehicle_id = non_empty(siri_ref(&activity.vehicle_monitoring_ref))
        .or_else(|| non_empty(siri_ref(&journey.vehicle_ref)))?
        .to_owned();
    let line_ref = siri_ref(&journey.line_ref).to_owned();
    let line_name = decode_text(&journey.published_line_name);

    Some(MonitoredJourney {
        vehicle_id,
        recorded_at: to_epoch(&activity.recorded_at_time)?,
        latitude: to_number(&journey.vehicle_location.latitude)?,
        longitude: to_number(&journey.vehicle_location.longitude)?,
        bearing: to_number(&journey.bearing).unwrap_or(0.0),
        line_name: if line_name.is_empty() { line_ref.clone() } else { line_name },
        line_ref,
        direction_id: to_direction_id(&decode_text(&journey.direction_name)),
        journey_name: decode_text(&journey.vehicle_journey_name),
        dated_journey_ref: journey.framed_vehicle_journey_ref.dated_vehicle_journey_ref,
        origin_stop_ref: siri_ref(&journey.origin_ref).to_owned(),
        destination_stop_ref: siri_ref(&journey.destination_ref).to_owned(),
        destination_name: decode_text(&journey.destination_name),
        origin_aimed_departure: to_epoch(&journey.origin_aimed_departure_time),
        delay: to_seconds(&journey.delay),
        link_distance: to_number(&activity.progress_between_stops.link_distance),
        link_progress: to_number(&activity.progress_between_stops.percentage),
        calls: to_calls(journey.monitored_call, journey.onward_calls.onward_call),
    })
}

/// Le prochain arrêt d'abord, puis ceux qui le suivent. Ils ne sont pas triés ici : le tri se fait une fois les quais
/// rapprochés du GTFS (cf. `calls::resolve_calls`).
fn to_calls(monitored_call: Option<RawCall>, onward_calls: Vec<RawCall>) -> Vec<MonitoredCall> {
    let mut calls: Vec<_> = monitored_call.and_then(|call| to_call(call, true)).into_iter().collect();

    for call in onward_calls.into_iter().filter_map(|call| to_call(call, false)) {
        // Le prochain arrêt est parfois redit parmi les suivants : le premier, mieux renseigné, l'emporte.
        if !calls.iter().any(|known| known.stop_ref == call.stop_ref && known.order == call.order) {
            calls.push(call);
        }
    }

    calls
}

fn to_call(call: RawCall, current: bool) -> Option<MonitoredCall> {
    Some(MonitoredCall {
        stop_ref: non_empty(siri_ref(&call.stop_point_ref))?.to_owned(),
        order: to_number(&call.order)? as u32,
        stop_name: decode_text(&call.stop_point_name),
        destination_display: decode_text(&call.destination_display),
        aimed_arrival: to_epoch(&call.aimed_arrival_time),
        expected_arrival: to_epoch(&call.expected_arrival_time),
        aimed_departure: to_epoch(&call.aimed_departure_time),
        expected_departure: to_epoch(&call.expected_departure_time),
        actual_arrival: to_epoch(&call.actual_arrival_time),
        actual_departure: to_epoch(&call.actual_departure_time),
        cancelled: call.arrival_status == "cancelled" || call.departure_status == "cancelled",
        boarding: match call.departure_boarding_activity.as_str() {
            "noBoarding" => Boarding::Forbidden,
            "passThru" => Boarding::PassThrough,
            _ => Boarding::Allowed,
        },
        distance: to_number(&call.distance_from_stop),
        stops_away: to_number(&call.number_of_stops_away),
        approaching: !call.arrival_proximity_text.is_empty(),
        current,
    })
}

fn non_empty(value: &str) -> Option<&str> {
    (!value.is_empty()).then_some(value)
}

/// L'identifiant utile d'une référence SIRI : l'avant-dernier segment, le dernier n'étant que le suffixe de portée
/// (« SIRI_NVP_037:StopPoint:BP:HECC11:LOC » → « HECC11 »). Une chaîne qui ne suit pas cette forme est rendue telle
/// quelle : mieux vaut relayer un identifiant inattendu que rien du tout.
fn siri_ref(value: &str) -> &str {
    value.rsplit(':').nth(1).and_then(non_empty).unwrap_or(value)
}

/// Développe les entités que la source laisse échapper dans ses libellés : elle les encode deux fois
/// (« Caen Presqu&amp;apos;ile »), et la lecture du XML n'en défait qu'une couche.
fn decode_text(value: &str) -> String {
    value
        .replace("&apos;", "'")
        .replace("&#39;", "'")
        .replace("&quot;", "\"")
        .replace("&lt;", "<")
        .replace("&gt;", ">")
        .replace("&amp;", "&")
        .trim()
        .to_owned()
}

/// Le SAE nomme ses sens « ALLER »/« RETOUR » pour le bus et « 1 »/« 2 » pour le tramway.
fn to_direction_id(name: &str) -> u32 {
    matches!(name.to_uppercase().as_str(), "RETOUR" | "2").into()
}

/// Une durée ISO 8601 (« PT295S », « -PT32S ») en secondes.
fn to_seconds(value: &str) -> Option<i64> {
    let span: Span = value.parse().ok()?;
    Some(span.total(SpanTotal::from(Unit::Second).days_are_24_hours()).ok()? as i64)
}

/// Le 1er janvier 2000. En deçà, c'est la sentinelle que la source emploie pour « aucun horaire »
/// (« 0001-01-01T00:00:00+00:09:21 », vue sur l'heure de départ d'un véhicule à son terminus).
const EARLIEST_PLAUSIBLE_TIME: i64 = 946_684_800;

fn to_epoch(value: &str) -> Option<i64> {
    let epoch = value.parse::<Timestamp>().ok()?.as_second();
    (epoch >= EARLIEST_PLAUSIBLE_TIME).then_some(epoch)
}

fn to_number(value: &str) -> Option<f64> {
    value.parse().ok().filter(|value: &f64| value.is_finite())
}

// --- Requêtes

pub struct Siri {
    client: Client,
    config: Config,
    /// Les lignes suivies, et l'instant de leur découverte (cf. [`LINES_DISCOVERY_TTL`]).
    lines: Option<(Vec<String>, Instant)>,
}

impl Siri {
    pub fn new(client: Client, config: Config) -> Self {
        Self { client, config, lines: None }
    }

    /// Relève l'ensemble des véhicules en ligne. Le service exigeant de déclarer les lignes demandées, elles sont
    /// d'abord découvertes puis portées toutes ensemble dans l'unique requête du relevé.
    pub async fn fetch_vehicle_monitoring(&mut self) -> Result<Vec<MonitoredJourney>> {
        let response = match &self.config.siri_fixture_path {
            Some(path) => {
                std::fs::read_to_string(path).with_context(|| format!("Unable to read {}", path.display()))?
            }
            None => {
                self.refresh_lines().await?;
                let lines = self.lines.as_ref().map(|(lines, _)| lines.as_slice()).unwrap_or_default();
                self.request(&vehicle_monitoring_request(&self.config.requestor_ref, lines)).await?
            }
        };
        parse_vehicle_monitoring(&response)
    }

    /// Une découverte qui échoue laisse la liste précédente en place plutôt que de priver le relevé de ses lignes.
    async fn refresh_lines(&mut self) -> Result<()> {
        if self.lines.as_ref().is_some_and(|(_, fetched_at)| fetched_at.elapsed() < LINES_DISCOVERY_TTL) {
            return Ok(());
        }

        let response = self.request(&lines_discovery_request(&self.config.requestor_ref)).await;
        match response.and_then(|response| parse_monitored_lines(&response)) {
            Ok(lines) => self.lines = Some((lines, Instant::now())),
            Err(error) if self.lines.is_some() => {
                eprintln!("⚠ Lines discovery failed, keeping the previous list: {error:#}")
            }
            Err(error) => return Err(error.context("Lines discovery failed")),
        }
        Ok(())
    }

    async fn request(&self, content: &str) -> Result<String> {
        if self.config.siri_endpoint.is_empty() {
            bail!("SIRI_ENDPOINT is not set: declare it, or replay a recording with SIRI_FIXTURE_PATH");
        }

        let envelope = format!(
            r#"<S:Envelope xmlns:S="http://schemas.xmlsoap.org/soap/envelope/"><S:Body>{content}</S:Body></S:Envelope>"#
        );
        let mut request = self
            .client
            .post(&self.config.siri_endpoint)
            .header(header::CONTENT_TYPE, "application/xml")
            .timeout(SIRI_TIMEOUT)
            .body(envelope);
        if let Some(key) = &self.config.siri_api_key {
            request = request.header("X-Gravitee-Api-Key", key);
        }

        // L'adresse du service n'est pas publique : elle n'a pas à paraître au journal.
        let response = request.send().await.map_err(reqwest::Error::without_url)?;
        ensure!(response.status().is_success(), "The SIRI service answered HTTP {}", response.status().as_u16());
        Ok(response.text().await.map_err(reqwest::Error::without_url)?)
    }
}

fn lines_discovery_request(requestor_ref: &str) -> String {
    format!(
        r#"<sw:LinesDiscovery xmlns:sw="http://wsdl.siri.org.uk" xmlns:siri="http://www.siri.org.uk/siri">
            <Request version="2.0:FR-IDF-2.4">
                <siri:RequestTimestamp>{:.3}</siri:RequestTimestamp>
                <siri:RequestorRef>{}</siri:RequestorRef>
                <siri:MessageIdentifier>{}</siri:MessageIdentifier>
            </Request>
            <RequestExtension/>
        </sw:LinesDiscovery>"#,
        Timestamp::now(),
        escape(requestor_ref),
        message_identifier()
    )
}

/// Le service n'accepte pas de requête sans `LineRef`, mais il en accepte autant que voulu dans la même. Les références
/// attendues sont celles que rend `LinesDiscovery`, entières (« SIRI_NVP_037:Line::T1:LOC »).
fn vehicle_monitoring_request(requestor_ref: &str, line_refs: &[String]) -> String {
    let timestamp = Timestamp::now();
    let requestor_ref = escape(requestor_ref);
    let message_identifier = message_identifier();
    let lines: String =
        line_refs.iter().map(|line_ref| format!("<siri:LineRef>{}</siri:LineRef>", escape(line_ref))).collect();

    format!(
        r#"<sw:GetVehicleMonitoring xmlns:sw="http://wsdl.siri.org.uk" xmlns:siri="http://www.siri.org.uk/siri">
            <ServiceRequestInfo>
                <siri:RequestTimestamp>{timestamp:.3}</siri:RequestTimestamp>
                <siri:RequestorRef>{requestor_ref}</siri:RequestorRef>
                <siri:MessageIdentifier>{message_identifier}</siri:MessageIdentifier>
            </ServiceRequestInfo>
            <Request version="2.0:FR-IDF-2.4">
                <siri:RequestTimestamp>{timestamp:.3}</siri:RequestTimestamp>
                <siri:MessageIdentifier>{message_identifier}</siri:MessageIdentifier>
                {lines}
            </Request>
            <RequestExtension/>
        </sw:GetVehicleMonitoring>"#
    )
}

fn message_identifier() -> String {
    format!("BUS-TRACKER.FR::Message::{}", Uuid::new_v4())
}

#[cfg(test)]
mod tests {
    use super::*;

    fn envelope(content: &str) -> String {
        format!(
            r#"<?xml version="1.0" encoding="UTF-8"?>
            <soapenv:Envelope xmlns:soapenv="http://schemas.xmlsoap.org/soap/envelope/"><soapenv:Header/>
            <soapenv:Body>{content}</soapenv:Body></soapenv:Envelope>"#
        )
    }

    fn journeys(activities: &str) -> Vec<MonitoredJourney> {
        parse_vehicle_monitoring(&envelope(&format!(
            r#"<GetVehicleMonitoringResponse xmlns="http://wsdl.siri.org.uk"><ServiceDeliveryInfo xmlns=""/><Answer xmlns="">
            <siri:VehicleMonitoringDelivery xmlns:siri="http://www.siri.org.uk/siri">{activities}
            </siri:VehicleMonitoringDelivery></Answer></GetVehicleMonitoringResponse>"#
        )))
        .unwrap()
    }

    fn activity(recorded_at: &str, journey: &str) -> String {
        format!(
            r#"<VehicleActivity xmlns="http://www.siri.org.uk/siri">
            <RecordedAtTime>{recorded_at}</RecordedAtTime>
            <VehicleMonitoringRef>SIRI_NVP_037:Vehicle::Keolis_363:LOC</VehicleMonitoringRef>
            <ProgressBetweenStops><LinkDistance>2141</LinkDistance><Percentage>75.1985</Percentage></ProgressBetweenStops>
            <MonitoredVehicleJourney>
                <LineRef>SIRI_NVP_037:Line::6A:LOC</LineRef>
                <VehicleLocation id="_"><Longitude>-0.3211</Longitude><Latitude>49.2045</Latitude></VehicleLocation>
                {journey}
            </MonitoredVehicleJourney></VehicleActivity>"#
        )
    }

    #[test]
    fn reads_journeys() {
        let journeys = journeys(&activity(
            "2026-12-22T07:38:01.47+01:00",
            r#"<DirectionName xml:lang="FR">RETOUR</DirectionName>
            <DestinationName xml:lang="FR">Caen Presqu&amp;apos;ile</DestinationName><Delay>-PT1M32S</Delay>
            <MonitoredCall><StopPointRef>SIRI_NVP_037:StopPoint:BP:CHHA01:LOC</StopPointRef><Order>2</Order>
                <ArrivalProximityText xml:lang="FR">Approche</ArrivalProximityText><ArrivalStopAssignment/>
                <ActualDepartureTime>0001-01-01T00:00:00+00:09:21</ActualDepartureTime></MonitoredCall>
            <OnwardCalls>
                <OnwardCall><StopPointRef>a:CHHA01:LOC</StopPointRef><Order>2</Order></OnwardCall>
                <OnwardCall><StopPointRef>a:LAZA01:LOC</StopPointRef><Order>3</Order>
                    <DepartureStatus>cancelled</DepartureStatus></OnwardCall>
                <OnwardCall><StopPointRef>a:NOORDER:LOC</StopPointRef></OnwardCall>
            </OnwardCalls>"#,
        ));

        let [journey] = journeys.as_slice() else { panic!("expected one journey") };
        assert_eq!((journey.vehicle_id.as_str(), journey.line_name.as_str()), ("Keolis_363", "6A"));
        assert_eq!((journey.direction_id, journey.delay), (1, Some(-92)));
        assert_eq!(journey.destination_name, "Caen Presqu'ile");
        assert_eq!(journey.link_distance, Some(2141.0));

        let [next, onward] = journey.calls.as_slice() else { panic!("expected two calls") };
        assert!(next.current && next.approaching && !next.cancelled);
        assert_eq!(next.actual_departure, None);
        assert_eq!((onward.stop_ref.as_str(), onward.order, onward.cancelled), ("LAZA01", 3, true));
    }

    #[test]
    fn keeps_the_latest_record_of_a_vehicle() {
        let name = |name| format!("<VehicleJourneyName>{name}</VehicleJourneyName>");
        let journeys = journeys(
            &[
                activity("2026-12-22T07:38:01+01:00", &name("new")),
                activity("2026-12-22T07:37:01+01:00", &name("old")),
                activity("", &name("undated")),
            ]
            .concat(),
        );
        assert_eq!(journeys.iter().map(|journey| journey.journey_name.as_str()).collect::<Vec<_>>(), ["new"]);
    }

    #[test]
    fn keeps_monitored_lines() {
        let line = |id, monitored| {
            format!("<AnnotatedLineRef><LineRef>{id}</LineRef><Monitored>{monitored}</Monitored></AnnotatedLineRef>")
        };
        let lines = |content: &str| {
            parse_monitored_lines(&envelope(&format!(
                "<LinesDiscoveryResponse><Answer>{content}</Answer></LinesDiscoveryResponse>"
            )))
        };
        let content = [line("5", true), line("T1", false), line("5", true), line("6A", true)].concat();
        assert_eq!(lines(&content).unwrap(), ["5", "6A"]);
        assert!(lines("").is_err());
    }

    #[test]
    fn rejects_soap_faults() {
        let fault = envelope("<soapenv:Fault><faultstring>Oops</faultstring></soapenv:Fault>");
        assert!(parse_monitored_lines(&fault).is_err());
        assert!(parse_vehicle_monitoring(&fault).is_err());
    }

    #[test]
    fn unexpected_references_are_kept() {
        assert_eq!(siri_ref("SIRI_NVP_037:Line::4:LOC"), "4");
        assert_eq!(siri_ref("plain"), "plain");
        assert_eq!(siri_ref("a::LOC"), "a::LOC");
    }
}

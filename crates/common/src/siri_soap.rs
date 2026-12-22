//! Client for the SIRI SOAP services: discovery of the lines, then their estimated timetable.
//!
//! What a producer reads of a journey is its own: it provides the type to deserialize.

use std::time::Duration;

use anyhow::{Context, Result};
use jiff::Timestamp;
use quick_xml::escape::escape;
use reqwest::{Client, header};
use serde::{Deserialize, de::DeserializeOwned};
use uuid::Uuid;

use crate::http;

pub struct Service {
    pub url: &'static str,
    pub requestor_ref: &'static str,
    /// Prepended to the message identifiers.
    pub message_prefix: &'static str,
    /// Whether the request itself is dated and identified, on top of its envelope.
    pub identified_requests: bool,
    pub timeout: Duration,
}

#[derive(Deserialize)]
#[serde(rename_all = "PascalCase")]
pub struct JourneyFrame<J> {
    pub recorded_at_time: Timestamp,
    #[serde(default = "Vec::new")]
    pub estimated_vehicle_journey: Vec<J>,
}

impl Service {
    /// Fetches the refs of the lines that are monitored in realtime.
    pub async fn fetch_monitored_lines(&self, client: &Client) -> Result<Vec<String>> {
        let content = format!(
            r#"<sw:LinesDiscovery xmlns:sw="http://wsdl.siri.org.uk" xmlns:siri="http://www.siri.org.uk/siri">
                <Request>{}</Request>
                <RequestExtension/>
            </sw:LinesDiscovery>"#,
            self.request_info(&self.identification())
        );
        parse_monitored_lines(&self.request(client, &content).await?)
    }

    /// Fetches the estimated timetable of the given lines.
    pub async fn fetch_estimated_timetable<J: DeserializeOwned>(
        &self,
        client: &Client,
        line_refs: &[String],
    ) -> Result<Vec<JourneyFrame<J>>> {
        let identification = self.identification();
        let lines: String = line_refs
            .iter()
            .map(|line_ref| {
                format!("<siri:LineDirection><siri:LineRef>{}</siri:LineRef></siri:LineDirection>", escape(line_ref))
            })
            .collect();
        let content = format!(
            r#"<sw:GetEstimatedTimetable xmlns:sw="http://wsdl.siri.org.uk" xmlns:siri="http://www.siri.org.uk/siri">
                <ServiceRequestInfo>{}</ServiceRequestInfo>
                <Request version="2.0:FR-IDF-2.4">{}<siri:Lines>{lines}</siri:Lines></Request>
                <RequestExtension/>
            </sw:GetEstimatedTimetable>"#,
            self.request_info(&identification),
            if self.identified_requests { identification.concat() } else { String::new() }
        );
        parse_estimated_timetable(&self.request(client, &content).await?)
    }

    /// Timestamp and identifier of a message.
    fn identification(&self) -> [String; 2] {
        [
            format!("<siri:RequestTimestamp>{:.3}</siri:RequestTimestamp>", Timestamp::now()),
            format!("<siri:MessageIdentifier>{}{}</siri:MessageIdentifier>", self.message_prefix, Uuid::new_v4()),
        ]
    }

    fn request_info(&self, [timestamp, identifier]: &[String; 2]) -> String {
        format!("{timestamp}<siri:RequestorRef>{}</siri:RequestorRef>{identifier}", self.requestor_ref)
    }

    /// Sends the given SOAP body content; returns the raw response.
    async fn request(&self, client: &Client, content: &str) -> Result<String> {
        let envelope = format!(
            r#"<S:Envelope xmlns:S="http://schemas.xmlsoap.org/soap/envelope/"><S:Body>{content}</S:Body></S:Envelope>"#
        );
        let request = client.post(self.url).header(header::CONTENT_TYPE, "application/xml").body(envelope);
        Ok(http::send(request, self.timeout).await?.text().await?)
    }
}

// --- Responses

// Namespace prefixes are ignored when deserializing.

#[derive(Deserialize)]
#[serde(rename_all = "PascalCase")]
struct Envelope<T> {
    body: T,
}

#[derive(Deserialize)]
#[serde(rename_all = "PascalCase")]
struct Response<T> {
    answer: T,
}

#[derive(Deserialize)]
#[serde(rename_all = "PascalCase")]
struct LinesDiscoveryBody {
    lines_discovery_response: Response<LinesDiscoveryAnswer>,
}

#[derive(Deserialize)]
#[serde(rename_all = "PascalCase")]
struct LinesDiscoveryAnswer {
    #[serde(default)]
    annotated_line_ref: Vec<AnnotatedLine>,
}

#[derive(Deserialize)]
#[serde(rename_all = "PascalCase")]
struct AnnotatedLine {
    line_ref: String,
    #[serde(default)]
    monitored: bool,
}

#[derive(Deserialize)]
#[serde(rename_all = "PascalCase")]
struct EstimatedTimetableBody<J> {
    get_estimated_timetable_response: Response<EstimatedTimetableAnswer<J>>,
}

#[derive(Deserialize)]
#[serde(rename_all = "PascalCase")]
struct EstimatedTimetableAnswer<J> {
    estimated_timetable_delivery: Option<EstimatedTimetableDelivery<J>>,
}

#[derive(Deserialize)]
#[serde(rename_all = "PascalCase")]
struct EstimatedTimetableDelivery<J> {
    #[serde(default = "Vec::new")]
    estimated_journey_version_frame: Vec<JourneyFrame<J>>,
}

fn parse_monitored_lines(xml: &str) -> Result<Vec<String>> {
    let body: LinesDiscoveryBody = parse(xml)?;
    let lines = body.lines_discovery_response.answer.annotated_line_ref;
    Ok(lines.into_iter().filter(|line| line.monitored).map(|line| line.line_ref).collect())
}

fn parse_estimated_timetable<J: DeserializeOwned>(xml: &str) -> Result<Vec<JourneyFrame<J>>> {
    let body: EstimatedTimetableBody<J> = parse(xml)?;
    let delivery = body.get_estimated_timetable_response.answer.estimated_timetable_delivery;
    Ok(delivery.map(|delivery| delivery.estimated_journey_version_frame).unwrap_or_default())
}

fn parse<T: DeserializeOwned>(xml: &str) -> Result<T> {
    let envelope: Envelope<T> = quick_xml::de::from_str(xml).context("Unexpected SIRI response")?;
    Ok(envelope.body)
}

/// Builds responses for the tests.
#[doc(hidden)]
pub mod testing {
    use super::*;

    /// Parses frames, given as the XML content of the delivery.
    pub fn frames<J: DeserializeOwned>(content: &str) -> Vec<JourneyFrame<J>> {
        let response = format!(
            r#"<?xml version='1.0' encoding='utf-8'?>
            <S:Envelope xmlns:S="http://schemas.xmlsoap.org/soap/envelope/"><S:Header/><S:Body>
                <sw:GetEstimatedTimetableResponse xmlns:sw="http://wsdl.siri.org.uk">
                    <ServiceDeliveryInfo xmlns=""/>
                    <Answer xmlns:siri="http://www.siri.org.uk/siri">
                        <siri:EstimatedTimetableDelivery version="2.0:FR-IDF-2.4">
                            <siri:Status>true</siri:Status>{content}
                        </siri:EstimatedTimetableDelivery>
                    </Answer>
                    <AnswerExtension/>
                </sw:GetEstimatedTimetableResponse>
            </S:Body></S:Envelope>"#
        );
        parse_estimated_timetable(&response).unwrap()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[derive(Deserialize)]
    #[serde(rename_all = "PascalCase")]
    struct Journey {
        line_ref: String,
    }

    fn envelope(content: &str) -> String {
        format!(
            r#"<?xml version='1.0' encoding='utf-8'?>
            <S:Envelope xmlns:S="http://schemas.xmlsoap.org/soap/envelope/"><S:Header/><S:Body>{content}</S:Body></S:Envelope>"#
        )
    }

    #[test]
    fn keeps_monitored_lines() {
        // With or without a prefix, depending on the service
        for prefix in ["", "siri:"] {
            let lines = |content: &str| {
                parse_monitored_lines(&envelope(&format!(
                    r#"<sw:LinesDiscoveryResponse><Answer version="2.0:FR-IDF-2.4"><{prefix}Status>true</{prefix}Status>
                    {content}</Answer><AnswerExtension xmlns=""/></sw:LinesDiscoveryResponse>"#
                )))
                .unwrap()
            };
            let line = |id, monitored| {
                format!(
                    "<{prefix}AnnotatedLineRef><{prefix}LineRef>{id}</{prefix}LineRef>\
                    <{prefix}LineName>A &lt;&gt; B</{prefix}LineName>\
                    <{prefix}Monitored>{monitored}</{prefix}Monitored></{prefix}AnnotatedLineRef>"
                )
            };
            assert!(lines("").is_empty());
            assert_eq!(lines(&line("15", true)), ["15"]);
            assert_eq!(lines(&[line("15", true), line("C1", false), line("C2", true)].concat()), ["15", "C2"]);
        }
    }

    #[test]
    fn reads_timetables() {
        let frames = |answer: &str| {
            let content = format!("<GetEstimatedTimetableResponse>{answer}</GetEstimatedTimetableResponse>");
            parse_estimated_timetable::<Journey>(&envelope(&content)).unwrap()
        };
        assert!(frames("<Answer/>").is_empty());
        assert!(frames("<Answer><siri:EstimatedTimetableDelivery/></Answer>").is_empty());

        let frame = |journeys: &str| {
            format!(
                "<siri:EstimatedJourneyVersionFrame><siri:RecordedAtTime>2026-12-21T23:00:00+01:00</siri:RecordedAtTime>\
                {journeys}</siri:EstimatedJourneyVersionFrame>"
            )
        };
        let journey = "<siri:EstimatedVehicleJourney><siri:LineRef>1</siri:LineRef></siri:EstimatedVehicleJourney>";
        let frames = frames(&format!(
            "<Answer><siri:EstimatedTimetableDelivery>{}{}</siri:EstimatedTimetableDelivery></Answer>",
            frame(""),
            frame(&journey.repeat(2))
        ));
        assert!(frames[0].estimated_vehicle_journey.is_empty());
        assert_eq!(frames[1].estimated_vehicle_journey.len(), 2);
        assert_eq!(frames[1].estimated_vehicle_journey[0].line_ref, "1");
        assert_eq!(frames[1].recorded_at_time.as_second(), 1_797_890_400);
    }

    #[test]
    fn rejects_soap_faults() {
        let fault = envelope("<S:Fault><faultstring>Oops</faultstring></S:Fault>");
        assert!(parse_monitored_lines(&fault).is_err());
        assert!(parse_estimated_timetable::<Journey>(&fault).is_err());
    }
}

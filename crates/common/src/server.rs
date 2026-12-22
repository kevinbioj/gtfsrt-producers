//! HTTP server exposing the feeds.

use std::sync::Arc;

use axum::{
    Router,
    extract::{Query, State},
    http::{HeaderMap, StatusCode, header},
    response::{IntoResponse, Response},
    routing::get,
};
use jiff::Timestamp;
use serde::Deserialize;

use crate::{
    feed::{Feeds, Format, Kind, body},
    rate_limit::limited,
    runtime::now,
};

/// How a producer exposes its feeds.
#[derive(Clone, Copy)]
pub struct Options {
    /// Feeds with their own route. The root holds them all.
    pub kinds: &'static [Kind],
    pub protobuf_type: &'static str,
    pub dating: Dating,
}

/// What the timestamp of a feed stands for.
#[derive(Clone, Copy, PartialEq, Eq)]
pub enum Dating {
    /// The time of the request: the producer vouches for its entities as long as it does not drop them.
    Request,
    /// The time of its content, the latest of its sections.
    Content,
    /// The same, which is also sent as `Last-Modified`: a client that already has this content gets a 304.
    Conditional,
}

pub const PROTOBUF: &str = "application/x-protobuf";
pub const OCTET_STREAM: &str = "application/octet-stream";

/// The most common way: feeds dated from the request.
pub const LIVE: Options =
    Options { kinds: &[Kind::TripUpdates, Kind::VehiclePositions], protobuf_type: PROTOBUF, dating: Dating::Request };

/// Routes of the feeds, under the rate limiter.
pub fn router(feeds: Arc<impl Feeds>, options: Options) -> Router {
    limited(routes(feeds, options))
}

/// The same routes, for a producer to add its own.
pub fn routes(feeds: Arc<impl Feeds>, options: Options) -> Router {
    let mut router = Router::new().route(
        "/",
        get(async move |state, Query(query): Query<CombinedQuery>, headers| {
            let format = if query.format.as_deref() == Some("json") { Format::Json } else { Format::Protobuf };
            respond(state, options, options.kinds, format, &headers)
        }),
    );
    for kind in options.kinds {
        let path = match kind {
            Kind::TripUpdates => "/trip-updates",
            Kind::VehiclePositions => "/vehicle-positions",
            Kind::ServiceAlerts => "/service-alerts",
        };
        for (suffix, format) in [("", Format::Protobuf), (".json", Format::Json)] {
            let kinds = std::slice::from_ref(kind);
            let handler = async move |state, headers: HeaderMap| respond(state, options, kinds, format, &headers);
            router = router.route(&format!("{path}{suffix}"), get(handler));
        }
    }
    router.with_state(feeds)
}

#[derive(Deserialize)]
struct CombinedQuery {
    format: Option<String>,
}

fn respond<F: Feeds>(
    State(feeds): State<Arc<F>>,
    options: Options,
    kinds: &[Kind],
    format: Format,
    headers: &HeaderMap,
) -> Response {
    let sections = feeds.sections(kinds);
    let content_type = match format {
        Format::Protobuf => options.protobuf_type,
        Format::Json => "application/json",
    };
    let content_type = [(header::CONTENT_TYPE, content_type)];

    let modified_at = sections.iter().map(|section| section.timestamp).max().unwrap_or_default();
    match options.dating {
        Dating::Request => (content_type, body(&sections, format, now())).into_response(),
        Dating::Content => (content_type, body(&sections, format, modified_at)).into_response(),
        Dating::Conditional => {
            let last_modified = [(header::LAST_MODIFIED, http_date(modified_at))];
            if is_known(headers, modified_at) {
                return (StatusCode::NOT_MODIFIED, last_modified).into_response();
            }
            (last_modified, content_type, body(&sections, format, modified_at)).into_response()
        }
    }
}

/// Whether the client already has what was modified at this time.
pub fn is_known(headers: &HeaderMap, modified_at: i64) -> bool {
    let known = headers.get(header::IF_MODIFIED_SINCE).and_then(|date| parse_http_date(date.to_str().ok()?));
    known.is_some_and(|known| modified_at <= known)
}

/// Formats a Unix timestamp, in seconds, as an HTTP date.
pub fn http_date(timestamp: i64) -> String {
    let timestamp = Timestamp::from_second(timestamp).unwrap_or(Timestamp::UNIX_EPOCH);
    timestamp.strftime("%a, %d %b %Y %H:%M:%S GMT").to_string()
}

pub fn parse_http_date(input: &str) -> Option<i64> {
    Some(jiff::fmt::rfc2822::parse(input).ok()?.timestamp().as_second())
}

#[cfg(test)]
mod tests {
    use axum::{
        body::{Body, Bytes},
        http::Request,
    };
    use http_body_util::BodyExt;
    use prost::Message;
    use tower::ServiceExt;

    use super::*;
    use crate::{
        feed::{Published, SectionBuilder},
        gtfs_rt::{FeedMessage, TripUpdate, VehiclePosition},
    };

    const MODIFIED_AT: i64 = 1_798_000_000;

    fn app(dating: Dating) -> Router {
        let feeds = Published::default();
        let mut trip_updates = SectionBuilder::default();
        trip_updates.push("T", &TripUpdate::default());
        let mut vehicle_positions = SectionBuilder::default();
        vehicle_positions.push("V", &VehiclePosition::default());
        feeds.set_all([
            (Kind::TripUpdates, trip_updates.finish(MODIFIED_AT - 10)),
            (Kind::VehiclePositions, vehicle_positions.finish(MODIFIED_AT)),
        ]);
        router(Arc::new(feeds), Options { dating, ..LIVE })
    }

    async fn fetch(app: &Router, uri: &str, since: Option<i64>) -> (StatusCode, HeaderMap, Bytes) {
        let mut request = Request::builder().uri(uri);
        if let Some(since) = since {
            request = request.header(header::IF_MODIFIED_SINCE, http_date(since));
        }
        let response = app.clone().oneshot(request.body(Body::empty()).unwrap()).await.unwrap();
        let (parts, body) = response.into_parts();
        (parts.status, parts.headers, body.collect().await.unwrap().to_bytes())
    }

    fn ids(protobuf: Bytes) -> Vec<String> {
        FeedMessage::decode(protobuf).unwrap().entity.into_iter().map(|entity| entity.id.unwrap()).collect()
    }

    #[tokio::test]
    async fn exposes_each_feed() {
        let app = app(Dating::Content);
        for (uri, expected) in
            [("/", &["T", "V"][..]), ("/trip-updates", &["T"][..]), ("/vehicle-positions", &["V"][..])]
        {
            let (_, headers, body) = fetch(&app, uri, Some(MODIFIED_AT)).await;
            assert_eq!(headers[header::CONTENT_TYPE], PROTOBUF);
            assert_eq!(headers["ratelimit-remaining"], "4");
            assert_eq!(ids(body), expected, "{uri}");
        }
        for uri in ["/?format=json", "/trip-updates.json"] {
            let (_, headers, body) = fetch(&app, uri, None).await;
            assert_eq!(headers[header::CONTENT_TYPE], "application/json");
            let feed: serde_json::Value = serde_json::from_slice(&body).unwrap();
            assert_eq!(feed["entity"][0]["id"], "T");
        }
        assert_eq!(fetch(&app, "/service-alerts", None).await.0, StatusCode::NOT_FOUND);
    }

    #[tokio::test]
    async fn known_feeds_are_not_sent_again() {
        let app = app(Dating::Conditional);
        let (status, headers, body) = fetch(&app, "/", Some(MODIFIED_AT)).await;
        assert_eq!((status, body.len()), (StatusCode::NOT_MODIFIED, 0));
        assert_eq!(headers[header::LAST_MODIFIED], "Wed, 23 Dec 2026 04:26:40 GMT");
        assert_eq!(fetch(&app, "/", Some(MODIFIED_AT - 1)).await.0, StatusCode::OK);
        assert_eq!(fetch(&app, "/trip-updates", Some(MODIFIED_AT - 10)).await.0, StatusCode::NOT_MODIFIED);
    }

    #[tokio::test]
    async fn refuses_too_many_requests() {
        let app = app(Dating::Request);
        for _ in 0..5 {
            assert_eq!(fetch(&app, "/", None).await.0, StatusCode::OK);
        }
        let (status, headers, body) = fetch(&app, "/", None).await;
        assert_eq!(status, StatusCode::TOO_MANY_REQUESTS);
        assert_eq!(headers[header::RETRY_AFTER], headers["ratelimit-reset"]);
        assert_eq!(body, r#"{"code":429,"message":"Too many requests, please try again later."}"#);
        assert_eq!(fetch(&app, "/trip-updates", None).await.0, StatusCode::OK);
    }
}

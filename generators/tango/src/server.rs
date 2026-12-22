//! HTTP server exposing the feeds.

use std::sync::Arc;

use axum::{
    Router,
    extract::{Query, State},
    http::{StatusCode, header},
    response::{IntoResponse, Response},
    routing::get,
};
use gtfsrt_common::server::PROTOBUF;
use serde::Deserialize;

use crate::{Caches, TRIP_UPDATES_URL, VEHICLE_POSITIONS_URL, feed::Cache};

pub fn router(caches: Arc<Caches>) -> Router {
    Router::new()
        .route(
            "/trip-updates",
            get(async |State(caches): SharedCaches, Query(query): Query<FeedQuery>| {
                respond(&caches.trip_updates, TRIP_UPDATES_URL, &query)
            }),
        )
        .route(
            "/vehicle-positions",
            get(async |State(caches): SharedCaches, Query(query): Query<FeedQuery>| {
                respond(&caches.vehicle_positions, VEHICLE_POSITIONS_URL, &query)
            }),
        )
        .with_state(caches)
}

type SharedCaches = State<Arc<Caches>>;

#[derive(Deserialize)]
struct FeedQuery {
    format: Option<String>,
}

/// Serves a feed, or redirects to its source as long as there is nothing to serve.
fn respond(cache: &Cache, source_url: &'static str, query: &FeedQuery) -> Response {
    let Some(feed) = cache.get() else {
        return (StatusCode::FOUND, [(header::LOCATION, source_url)]).into_response();
    };

    if query.format.as_deref() == Some("json") {
        ([(header::CONTENT_TYPE, "application/json")], feed.json()).into_response()
    } else {
        ([(header::CONTENT_TYPE, PROTOBUF)], feed.protobuf.clone()).into_response()
    }
}

//! Ce que TCAR ajoute à l'administration des perturbations : les courses supprimées, et les timelines.
mod csv;
mod missed_trips;
mod timeline;

use std::sync::Arc;

use axum::Router;
use axum::routing::{delete, get, put};

use crate::app::App;

pub fn sections() -> Router<Arc<App>> {
    Router::new()
        .route("/admin/api/missed-trips", get(missed_trips::list).post(missed_trips::cancel))
        .route("/admin/api/missed-trips/export", get(missed_trips::export))
        .route("/admin/api/missed-trips/departures", get(missed_trips::departures))
        .route("/admin/api/missed-trips/{run}/restored", put(missed_trips::set_restored))
        .route("/admin/api/timeline", get(timeline::day))
        .route("/admin/api/timeline/export", get(timeline::export_day))
        .route("/admin/api/timeline/courses/{course_id}", get(timeline::course))
        .route("/admin/api/timeline/courses/{course_id}/vehicles/{vehicle_id}", delete(timeline::dismiss_vehicle))
        .route("/admin/api/vehicle-timeline", get(timeline::vehicles))
        .route("/admin/api/vehicle-timeline/vehicles/{vehicle_id}", get(timeline::track))
        .route("/admin/api/vehicle-timeline/vehicles/{vehicle_id}/export", get(timeline::export_track))
}

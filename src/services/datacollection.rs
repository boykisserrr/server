use axum::{
    Json, Router,
    http::{StatusCode, header},
    response::{IntoResponse, Response},
    routing::{get, post},
};
use serde_json::{Value, json};

use crate::state::AppState;

async fn health() -> Response {
    (
        [(header::CONTENT_TYPE, "text/plain; charset=utf-8")],
        "hello, world!",
    )
        .into_response()
}

/// Telemetry drop-off: the body is discarded and every event is acknowledged.
async fn single_event() -> Json<Value> {
    Json(json!({}))
}

/// A batch is acknowledged with an array, one empty result per event.
async fn batch_events() -> Json<Value> {
    Json(json!([]))
}

/// Nothing is sampled because nothing is collected.
async fn sampling() -> (StatusCode, Json<Value>) {
    (StatusCode::OK, Json(json!([])))
}

pub fn router() -> Router<AppState> {
    Router::new()
        .route("/", get(health))
        .route("/data/event", post(single_event))
        .route("/data/events", post(batch_events))
        .route("/sampling", get(sampling))
}

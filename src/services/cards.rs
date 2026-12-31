use axum::{
    Json, Router,
    extract::Path,
    http::{HeaderMap, StatusCode, header},
    response::{IntoResponse, Response},
    routing::get,
};

use crate::{auth::require_claims, state::AppState};

async fn health() -> Response {
    (
        [(header::CONTENT_TYPE, "text/plain; charset=utf-8")],
        "hello, world!",
    )
        .into_response()
}

async fn channel_messages(
    axum::extract::State(state): axum::extract::State<AppState>,
    headers: HeaderMap,
    Path(channel): Path<String>,
) -> Response {
    if require_claims(&state, &headers).is_err() {
        return StatusCode::UNAUTHORIZED.into_response();
    }
    match channel.as_str() {
        // GetChannelMessages decodes a bare list; no campaigns are configured locally.
        "None" | "Announcements" | "JustInTimeTutorials" => {
            Json(Vec::<serde_json::Value>::new()).into_response()
        }
        _ => StatusCode::BAD_REQUEST.into_response(),
    }
}

pub fn router() -> Router<AppState> {
    Router::new()
        .route("/", get(health))
        .route("/iam/me/channels/{channel}", get(channel_messages))
}

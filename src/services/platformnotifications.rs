use axum::{
    Json, Router,
    extract::{Path, State},
    http::{HeaderMap, StatusCode, header},
    response::{IntoResponse, Response},
    routing::get,
};
use serde_json::{Value, json};

use crate::{auth::require_claims, state::AppState};

async fn health() -> Response {
    (
        [(header::CONTENT_TYPE, "text/plain; charset=utf-8")],
        "hello, world!",
    )
        .into_response()
}

fn authed(state: &AppState, headers: &HeaderMap) -> bool {
    require_claims(state, headers).is_ok()
}

async fn gameplay_invites(
    State(state): State<AppState>,
    headers: HeaderMap,
    Path(id): Path<String>,
) -> Response {
    // The upstream route constrains `{id}` to digits; a non-numeric value never matches.
    if id.is_empty() || !id.chars().all(|c| c.is_ascii_digit()) {
        return StatusCode::NOT_FOUND.into_response();
    }
    if !authed(&state, &headers) {
        return StatusCode::UNAUTHORIZED.into_response();
    }
    Json(true).into_response()
}

async fn categories() -> Json<Value> {
    let results = json!([
        {
            "CategoryId": 2,
            "Importance": 0,
            "Name": "Friends",
            "Description": "Friend requests and friend activity [STUB — recflare sends no notifications yet]",
            "IsMuteable": true,
        }
    ]);
    Json(json!({
        "Results": results,
        "TotalResults": 1,
    }))
}

async fn crm_config(State(state): State<AppState>, headers: HeaderMap) -> Response {
    if !authed(&state, &headers) {
        return StatusCode::UNAUTHORIZED.into_response();
    }
    Json(json!({
        "Value": {
            "UserConfig": {
                "AssignedCrmType": 0,
                "AssignedPushNotificationService": null,
                "AllowPush": false
            },
            "BrazeConfig": null
        },
        "Success": true,
        "Error": null,
        "error_id": null
    }))
    .into_response()
}

async fn preferences(State(state): State<AppState>, headers: HeaderMap) -> Response {
    if !authed(&state, &headers) {
        return StatusCode::UNAUTHORIZED.into_response();
    }
    Json(json!({ "MutedCategories": [] })).into_response()
}

pub fn router() -> Router<AppState> {
    Router::new()
        .route("/", get(health))
        .route(
            "/accounts/{id}/receives/GameplayInvites",
            get(gameplay_invites),
        )
        .route("/config/categories", get(categories))
        .route("/crm/me/config/v3", get(crm_config))
        .route("/preferences", get(preferences))
}

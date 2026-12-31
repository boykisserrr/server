use std::time::Duration;

use axum::{
    Json, Router,
    extract::{Path, State},
    http::{HeaderMap, StatusCode, header},
    response::{IntoResponse, Response},
    routing::{get, post},
};
use serde_json::{Value, json};

use crate::{
    auth::{load_account, require_claims},
    state::AppState,
    util::{now_iso, query_get},
};

fn text_response(text: &'static str) -> Response {
    ([(header::CONTENT_TYPE, "text/plain; charset=utf-8")], text).into_response()
}

fn fail(status: StatusCode, error: &str) -> Response {
    (
        status,
        Json(json!({ "success": false, "error": error, "value": null })),
    )
        .into_response()
}

fn ok_value(value: Value) -> Response {
    Json(json!({ "success": true, "error": null, "value": value })).into_response()
}

async fn health() -> Response {
    text_response("hello, world!")
}

async fn access_override(
    State(state): State<AppState>,
    headers: HeaderMap,
    Path(account_id): Path<String>,
) -> Response {
    let Ok(caller) = require_claims(&state, &headers) else {
        return StatusCode::UNAUTHORIZED.into_response();
    };
    let Some(caller_id) = caller.account_id() else {
        return StatusCode::UNAUTHORIZED.into_response();
    };
    let Ok(id) = account_id.parse::<i64>() else {
        return StatusCode::BAD_REQUEST.into_response();
    };
    if id <= 0 {
        return StatusCode::BAD_REQUEST.into_response();
    }
    let is_staff = caller.is_staff();
    if caller_id != id && !is_staff {
        return StatusCode::FORBIDDEN.into_response();
    }
    let account = load_account(&state, id).await.ok().flatten();
    let Some(account) = account else {
        return StatusCode::FORBIDDEN.into_response();
    };
    let role_studio = account
        .roles
        .iter()
        .any(|r| matches!(r.as_str(), "betastudio" | "admin" | "developer"));
    let is_admin = account
        .roles
        .iter()
        .any(|r| matches!(r.as_str(), "admin" | "developer"));
    let (flags, studio_grant) = {
        let conn = state.db.lock().await;
        let _ = crate::services::avatar_items::ensure_schema_sync(&conn);
        (
            crate::services::avatar_items::access_flags_sync(&conn, id),
            crate::services::avatar_items::has_studio_grant_sync(&conn, id),
        )
    };
    let has_studio = role_studio || studio_grant || flags != 0;
    let studio_access = if has_studio { 1 } else { 2 };
    let avatar_flags = if is_admin { flags | 15 } else { flags };
    let now = now_iso();
    Json(json!({
        "AccountId": id,
        "StudioAccess": studio_access,
        "AvatarStudioAccess": avatar_flags,
        "CreatedAt": now,
        "ModifiedAt": now,
    }))
    .into_response()
}

async fn chip_recommendations() -> Json<Value> {
    Json(json!([]))
}

async fn cloud_builds_for_room() -> Json<Value> {
    Json(json!({ "results": [], "totalResults": 0 }))
}

async fn from_editor() -> Response {
    fail(
        StatusCode::SERVICE_UNAVAILABLE,
        "Cloud building is not configured.",
    )
}

async fn rate_limit_config() -> Json<Value> {
    Json(json!({
        "buildThrottleIntervalHours": 1,
        "warnAfterBuildsPerInterval": 90,
        "maxBuildsPerInterval": 100,
    }))
}

async fn build_count_for_user(State(state): State<AppState>, headers: HeaderMap) -> Response {
    let Ok(claims) = require_claims(&state, &headers) else {
        return StatusCode::UNAUTHORIZED.into_response();
    };
    let Some(account_id) = claims.account_id() else {
        return StatusCode::UNAUTHORIZED.into_response();
    };
    let now = chrono::Utc::now();
    let start =
        now - chrono::Duration::from_std(Duration::from_secs(30 * 24 * 3600)).unwrap_or_default();
    Json(json!({
        "success": true,
        "error": null,
        "value": {
            "accountId": account_id,
            "startTime": start.to_rfc3339_opts(chrono::SecondsFormat::Millis, true),
            "endTime": now.to_rfc3339_opts(chrono::SecondsFormat::Millis, true),
            "subRoomTotalBuildCount": 0,
            "subRoomFailedBuildCount": 0,
            "avatarItemTotalBuildCount": 0,
            "avatarItemFailedBuildCount": 0
        }
    }))
    .into_response()
}

async fn owners_in_room(State(state): State<AppState>, headers: HeaderMap) -> Response {
    if require_claims(&state, &headers).is_err() {
        return StatusCode::UNAUTHORIZED.into_response();
    }
    ok_value(json!([]))
}

async fn create_cloud_build(State(state): State<AppState>, headers: HeaderMap) -> Response {
    let Ok(claims) = require_claims(&state, &headers) else {
        return StatusCode::UNAUTHORIZED.into_response();
    };
    if !claims.has_role("betastudio") && !claims.has_role("admin") && !claims.has_role("developer")
    {
        return fail(
            StatusCode::FORBIDDEN,
            "Studio upload authorization is required.",
        );
    }
    fail(
        StatusCode::SERVICE_UNAVAILABLE,
        "Cloud building is not configured.",
    )
}

async fn custom_avatar_builds(
    State(state): State<AppState>,
    headers: HeaderMap,
    Path(_item_id): Path<String>,
) -> Response {
    if require_claims(&state, &headers).is_err() {
        return StatusCode::UNAUTHORIZED.into_response();
    }
    Json(json!({ "results": [], "totalResults": 0 })).into_response()
}

async fn custom_avatar_build_save(
    State(state): State<AppState>,
    headers: HeaderMap,
    Path((_item_id, _save_id)): Path<(String, String)>,
) -> Response {
    if require_claims(&state, &headers).is_err() {
        return StatusCode::UNAUTHORIZED.into_response();
    }
    fail(
        StatusCode::SERVICE_UNAVAILABLE,
        "Cloud building is not configured.",
    )
}

async fn custom_avatar_build_new_version(
    State(state): State<AppState>,
    headers: HeaderMap,
) -> Response {
    if require_claims(&state, &headers).is_err() {
        return StatusCode::UNAUTHORIZED.into_response();
    }
    fail(
        StatusCode::SERVICE_UNAVAILABLE,
        "Cloud building is not configured.",
    )
}

async fn cloud_build_by_id(uri: axum::http::Uri) -> Response {
    let id = query_get(uri.query(), "cloudBuildId").unwrap_or_default();
    if id.is_empty() || !id.chars().all(|c| c.is_ascii_digit()) {
        return fail(StatusCode::BAD_REQUEST, "Invalid build ID.");
    }
    fail(StatusCode::NOT_FOUND, "No such build.")
}

async fn cancel_cloud_build(State(state): State<AppState>, headers: HeaderMap) -> Response {
    if require_claims(&state, &headers).is_err() {
        return StatusCode::UNAUTHORIZED.into_response();
    }
    fail(StatusCode::NOT_FOUND, "No accessible build.")
}

async fn not_configured() -> Response {
    fail(
        StatusCode::SERVICE_UNAVAILABLE,
        "Cloud building is not configured.",
    )
}

async fn not_found() -> Response {
    StatusCode::NOT_FOUND.into_response()
}

async fn avatar_item_upload(State(state): State<AppState>, headers: HeaderMap) -> Response {
    if require_claims(&state, &headers).is_err() {
        return fail(StatusCode::UNAUTHORIZED, "Sign in to upload.");
    }
    fail(
        StatusCode::NOT_IMPLEMENTED,
        "Avatar item uploads are not available on this local server.",
    )
}

/// The optional PatchKit/Studio distribution catalog is not configured locally.
async fn distribution_root(Path(_secret): Path<String>) -> Response {
    StatusCode::NOT_FOUND.into_response()
}

async fn distribution_rest(Path((_secret, _rest)): Path<(String, String)>) -> Response {
    StatusCode::NOT_FOUND.into_response()
}

pub fn router() -> Router<AppState> {
    Router::new()
        .route("/", get(health))
        .route("/access/override/{account_id}", get(access_override))
        .route(
            "/commonQuery/rrstudio/chiprecommendations",
            get(chip_recommendations),
        )
        .route("/cloud-builds", get(cloud_build_by_id))
        .route(
            "/cloud-builds/cancel",
            post(cancel_cloud_build).put(cancel_cloud_build),
        )
        .route("/cloud-builds/for-room", get(cloud_builds_for_room))
        .route("/cloud-builds/from-editor", post(from_editor))
        .route(
            "/cloud-builds/get-rate-limit-config",
            get(rate_limit_config),
        )
        .route(
            "/cloud-builds/get-build-count-for-user",
            get(build_count_for_user),
        )
        .route("/cloud-builds/create", post(create_cloud_build))
        .route(
            "/cloud-builds/custom-avatar-item/{item_id}",
            get(custom_avatar_builds),
        )
        .route(
            "/cloud-builds/custom-avatar-item/{item_id}/save/{save_id}",
            post(custom_avatar_build_save),
        )
        .route(
            "/cloud-builds/custom-avatar-item/create-for-new-build-version",
            post(custom_avatar_build_new_version),
        )
        .route("/collaboration/owners-in-room", get(owners_in_room))
        .route(
            "/avatar-items",
            post(crate::services::avatar_items::upload_avatar_item),
        )
        .route("/1/apps/{secret}", get(distribution_root))
        .route("/1/apps/{secret}/{*rest}", get(distribution_rest))
        .route("/internal/cloud-builds/{*rest}", post(not_configured))
        .route("/{*rest}", axum::routing::any(not_found))
}

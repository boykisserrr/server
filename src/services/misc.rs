use axum::{
    Json, Router,
    body::Bytes,
    extract::State,
    http::{HeaderMap, StatusCode, Uri},
    response::{IntoResponse, Response},
    routing::{delete, get, post, put},
};
use rusqlite::params;
use serde_json::{Value, json};

use crate::{
    auth::{optional_claims, require_claims},
    error::{ApiError, ApiResult},
    state::AppState,
    util::{now_secs, ok, query_get},
};

// ---- Notifications (REST side only) ----------------------------------------

fn require_staff(state: &AppState, headers: &HeaderMap) -> Result<i64, ApiError> {
    let Some(claims) = optional_claims(state, headers) else {
        return Err(ApiError::new(StatusCode::UNAUTHORIZED, "Unauthorized"));
    };
    if !claims.is_staff() {
        return Err(ApiError::new(StatusCode::FORBIDDEN, "Forbidden"));
    }
    claims
        .account_id()
        .ok_or_else(|| ApiError::new(StatusCode::UNAUTHORIZED, "Unauthorized"))
}

async fn negotiate(uri: Uri) -> Json<Value> {
    let version = query_get(uri.query(), "negotiateVersion")
        .and_then(|v| v.parse::<i64>().ok())
        .unwrap_or(0);
    let id = uuid::Uuid::new_v4().to_string();
    Json(json!({
        "negotiateVersion": version,
        "connectionId": id,
        "connectionToken": id,
        "availableTransports": [{ "transport": "WebSockets", "transferFormats": ["Text"] }],
    }))
}

async fn hub_socket(headers: HeaderMap) -> Response {
    let upgrade = headers
        .get("upgrade")
        .and_then(|v| v.to_str().ok())
        .unwrap_or("")
        .to_ascii_lowercase();
    if upgrade != "websocket" {
        return (
            StatusCode::UPGRADE_REQUIRED,
            Json(json!({ "error": "Expected a WebSocket upgrade request" })),
        )
            .into_response();
    }
    // SignalR is a stateful WebSocket protocol. This local server stores notifications
    // durably so clients can fetch them over REST, but it does not host the hub socket.
    (
        StatusCode::NOT_IMPLEMENTED,
        Json(json!({
            "error": "The SignalR notifications hub is not available in the local Rust server. Notifications are stored and can be read through the REST endpoints."
        })),
    )
        .into_response()
}

async fn notify(State(state): State<AppState>, headers: HeaderMap, body: Bytes) -> ApiResult {
    let _admin = require_staff(&state, &headers)?;
    let value: Value = serde_json::from_slice(&body).unwrap_or(Value::Null);
    let Some(player_id) = value.get("playerId").and_then(Value::as_i64) else {
        return Err(ApiError::bad_request(
            "playerId and notificationType are required",
        ));
    };
    let Some(notification_type) = value.get("notificationType") else {
        return Err(ApiError::bad_request(
            "playerId and notificationType are required",
        ));
    };
    if !notification_type.is_number() && !notification_type.is_string() {
        return Err(ApiError::bad_request(
            "playerId and notificationType are required",
        ));
    }
    let data = value.get("data").cloned().unwrap_or_else(|| json!({}));
    let stored = json!({ "notificationType": notification_type, "data": data });
    let conn = state.db.lock().await;
    conn.execute(
        "INSERT INTO notifications (account_id, data, read, created_at) VALUES (?1, ?2, 0, ?3)",
        params![player_id, stored.to_string(), now_secs()],
    )?;
    let id = conn.last_insert_rowid();
    ok(json!({ "success": true, "queued": true, "delivered": 0, "notificationId": id }))
}

async fn broadcast(State(state): State<AppState>, headers: HeaderMap, body: Bytes) -> ApiResult {
    let _admin = require_staff(&state, &headers)?;
    let value: Value = serde_json::from_slice(&body).unwrap_or(Value::Null);
    let Some(notification_type) = value.get("notificationType") else {
        return Err(ApiError::bad_request("notificationType is required"));
    };
    if !notification_type.is_number() && !notification_type.is_string() {
        return Err(ApiError::bad_request("notificationType is required"));
    }
    let data = value.get("data").cloned().unwrap_or_else(|| json!({}));
    let stored = json!({ "notificationType": notification_type, "data": data }).to_string();
    let conn = state.db.lock().await;
    conn.execute(
        "INSERT INTO notifications (account_id, data, read, created_at)
         SELECT account_id, ?1, 0, ?2 FROM accounts WHERE account_id > 0",
        params![stored, now_secs()],
    )?;
    ok(json!({ "success": true, "queued": true, "delivered": 0 }))
}

async fn coach_message_all(
    State(state): State<AppState>,
    headers: HeaderMap,
    body: Bytes,
) -> ApiResult {
    let _admin = require_staff(&state, &headers)?;
    let value: Value = serde_json::from_slice(&body).unwrap_or(Value::Null);
    let content = value
        .get("messageContent")
        .and_then(Value::as_str)
        .unwrap_or("")
        .trim();
    if content.is_empty() {
        return Err(ApiError::bad_request("messageContent is required"));
    }
    let stored = json!({ "notificationType": "CoachMessage", "data": content }).to_string();
    let conn = state.db.lock().await;
    conn.execute(
        "INSERT INTO notifications (account_id, data, read, created_at)
         SELECT account_id, ?1, 0, ?2 FROM accounts WHERE account_id > 0",
        params![stored, now_secs()],
    )?;
    ok(json!({ "success": true, "sent": 0, "queued": true }))
}

async fn coach_message(
    State(state): State<AppState>,
    headers: HeaderMap,
    body: Bytes,
) -> ApiResult {
    let _admin = require_staff(&state, &headers)?;
    let value: Value = serde_json::from_slice(&body).unwrap_or(Value::Null);
    let Some(player_id) = value.get("playerId").and_then(Value::as_i64) else {
        return Err(ApiError::bad_request("playerId is required"));
    };
    let content = value
        .get("messageContent")
        .and_then(Value::as_str)
        .unwrap_or("")
        .trim();
    if content.is_empty() {
        return Err(ApiError::bad_request("messageContent is required"));
    }
    let stored = json!({ "notificationType": "CoachMessage", "data": content }).to_string();
    let conn = state.db.lock().await;
    conn.execute(
        "INSERT INTO notifications (account_id, data, read, created_at) VALUES (?1, ?2, 0, ?3)",
        params![player_id, stored, now_secs()],
    )?;
    let id = conn.last_insert_rowid();
    ok(json!({ "success": true, "notificationId": id, "queued": true, "delivered": 0 }))
}

async fn hub_state(State(state): State<AppState>, headers: HeaderMap) -> ApiResult {
    let _admin = require_staff(&state, &headers)?;
    let conn = state.db.lock().await;
    let pending: i64 = conn.query_row(
        "SELECT COUNT(*) FROM notifications WHERE read = 0",
        [],
        |row| row.get(0),
    )?;
    ok(json!({ "connections": [], "pending": pending, "subscribedPlayers": [] }))
}

async fn clear_pending(State(state): State<AppState>, headers: HeaderMap, uri: Uri) -> ApiResult {
    let _admin = require_staff(&state, &headers)?;
    let raw_player = query_get(uri.query(), "playerId");
    let all = query_get(uri.query(), "all")
        .map(|v| v == "true")
        .unwrap_or(false);
    let player_id = match raw_player {
        Some(raw) => Some(
            raw.parse::<i64>()
                .map_err(|_| ApiError::bad_request("playerId must be an integer"))?,
        ),
        None => None,
    };
    if player_id.is_none() && !all {
        return Err(ApiError::bad_request(
            "pass playerId, or all=true to clear every queue",
        ));
    }
    let conn = state.db.lock().await;
    let cleared = match player_id {
        Some(id) => conn.execute(
            "DELETE FROM notifications WHERE account_id = ?1 AND read = 0",
            params![id],
        )?,
        None => conn.execute("DELETE FROM notifications WHERE read = 0", [])?,
    };
    ok(json!({ "success": true, "cleared": cleared }))
}

pub fn notify_router() -> Router<AppState> {
    Router::new()
        .route(
            "/",
            get(|| async { Json(json!({ "service": "notify", "status": "ok" })) }),
        )
        .route("/hub/v1/negotiate", post(negotiate))
        .route("/hub/v1", get(hub_socket))
        .route("/internal/notify", post(notify))
        .route("/internal/broadcast", post(broadcast))
        .route("/internal/coach-message-all", post(coach_message_all))
        .route("/internal/coach-message", post(coach_message))
        .route("/internal/hub-state", get(hub_state))
        .route("/internal/hub-state/pending", delete(clear_pending))
}

// ---- Roomie / Game AI / Maker AI (safe local stubs) ------------------------

const INT32_MAX: i64 = 2_147_483_647;

fn ai_auth(state: &AppState, headers: &HeaderMap) -> Result<crate::auth::TokenClaims, ApiError> {
    optional_claims(state, headers).ok_or_else(|| ApiError::new(StatusCode::UNAUTHORIZED, ""))
}

async fn ai_health() -> Json<Value> {
    Json(json!({ "service": "ai", "status": "ok" }))
}

async fn game_ai_access(State(state): State<AppState>, headers: HeaderMap) -> ApiResult {
    let claims = ai_auth(&state, &headers)?;
    if claims.build().as_str() >= "20260323" {
        ok(json!({ "Success": true, "Error": Value::Null, "error_id": Value::Null }))
    } else {
        ok(json!({
            "success": false,
            "error_id": "AI.RoomDoesNotSupportGameAI",
            "error": "This room does not support Rec Room Game AI",
        }))
    }
}

async fn game_ai_spend(
    State(state): State<AppState>,
    headers: HeaderMap,
    axum::extract::Path(room_id): axum::extract::Path<String>,
) -> ApiResult {
    let claims = ai_auth(&state, &headers)?;
    let _ = room_id;
    if claims.build().as_str() >= "20260323" {
        ok(json!({
            "Success": true,
            "Error": Value::Null,
            "error_id": Value::Null,
            "Value": {
                "GameAIStatus": { "Success": true, "Error": Value::Null, "error_id": Value::Null },
                "PromoBalanceStatus": 2,
                "AmountSpent": 0,
                "AmountSpentSince": Value::Null,
                "AvailableBalance": 1000,
            }
        }))
    } else {
        ok(json!({
            "success": false,
            "error_id": "AI.RoomDoesNotSupportGameAI",
            "error": "This room does not support Rec Room Game AI",
            "value": Value::Null,
        }))
    }
}

async fn roomie_access(State(state): State<AppState>, headers: HeaderMap) -> ApiResult {
    let _claims = ai_auth(&state, &headers)?;
    ok(json!({
        "success": true,
        "error_id": Value::Null,
        "error": Value::Null,
        "value": {
            "MaxEnergyFromSubscriptions": INT32_MAX,
            "EnergyLeft": INT32_MAX,
            "NextSubscriptionEnergyRechargeAt": Value::Null,
            "OutputAudioEnabled": true,
        }
    }))
}

async fn roomie_spend(State(state): State<AppState>, headers: HeaderMap) -> ApiResult {
    let _claims = ai_auth(&state, &headers)?;
    ok(
        json!({ "success": true, "error_id": Value::Null, "error": Value::Null, "value": Value::Null }),
    )
}

async fn roomie_facts(State(state): State<AppState>, headers: HeaderMap) -> ApiResult {
    let _claims = ai_auth(&state, &headers)?;
    ok(json!({ "UserContext": "", "UserFacts": [] }))
}

async fn roomie_process(State(state): State<AppState>, headers: HeaderMap) -> ApiResult {
    let _claims = ai_auth(&state, &headers)?;
    ok(json!({
        "Success": true,
        "Error": Value::Null,
        "error_id": Value::Null,
        "UserContext": "",
        "UserFacts": [],
    }))
}

async fn maker_ai_access(State(state): State<AppState>, headers: HeaderMap) -> ApiResult {
    let _claims = ai_auth(&state, &headers)?;
    ok(json!({ "Success": true, "Error": Value::Null, "error_id": Value::Null }))
}

async fn maker_ai_balances(State(state): State<AppState>, headers: HeaderMap) -> ApiResult {
    let _claims = ai_auth(&state, &headers)?;
    ok(json!({
        "UsageDollars": 0,
        "UsersMaxUsageDollars": 0,
        "RRPlusUsageDollars": 0,
        "UsersMaxRRPlusUsageDollars": 0,
        "TimeBalanceStatus": "Empty",
        "TimeExpiresAt": "0001-01-01T00:00:00",
        "UsageBalanceStatus": "Good",
        "UsagePercent": 0,
        "RRPlusUsageBalanceStatus": "Good",
        "RRPlusUsagePercent": 0,
    }))
}

async fn roomie_chat(State(state): State<AppState>, headers: HeaderMap) -> ApiResult {
    let _claims = ai_auth(&state, &headers)?;
    ok(json!({
        "Value": Value::Null,
        "Success": false,
        "Error": "Roomie chat is not available on this server",
        "error_id": Value::Null,
    }))
}

async fn roomie_describe(State(state): State<AppState>, headers: HeaderMap) -> ApiResult {
    let _claims = ai_auth(&state, &headers)?;
    ok(json!({
        "Value": Value::Null,
        "Success": false,
        "Error": "Roomie cannot look at images on this server",
        "error_id": Value::Null,
    }))
}

async fn realtime_create(State(state): State<AppState>, headers: HeaderMap) -> ApiResult {
    let _claims = ai_auth(&state, &headers)?;
    ok(json!({
        "success": false,
        "error": "Realtime AI sessions are not available on this server",
        "error_id": "",
        "value": Value::Null,
    }))
}

async fn realtime_logs(State(state): State<AppState>, headers: HeaderMap) -> ApiResult {
    let _claims = ai_auth(&state, &headers)?;
    ok(json!({ "success": true, "error_id": Value::Null, "error": Value::Null }))
}

async fn roomie_key_get(State(state): State<AppState>, headers: HeaderMap) -> ApiResult {
    let _claims = ai_auth(&state, &headers)?;
    ok(json!({ "available": false, "configured": false, "updatedAt": Value::Null }))
}

async fn roomie_key_put(State(state): State<AppState>, headers: HeaderMap) -> ApiResult {
    let _claims = ai_auth(&state, &headers)?;
    Err(ApiError::new(
        StatusCode::SERVICE_UNAVAILABLE,
        "Roomie API keys are not enabled on this server.",
    ))
}

async fn roomie_key_delete(State(state): State<AppState>, headers: HeaderMap) -> ApiResult {
    let _claims = ai_auth(&state, &headers)?;
    ok(json!({ "available": false, "configured": false, "updatedAt": Value::Null }))
}

async fn ai_openapi() -> ApiResult {
    ok(json!({
        "openapi": "3.1.0",
        "info": { "title": "recflare ai (Rust)", "version": env!("CARGO_PKG_VERSION") },
        "paths": {}
    }))
}

pub fn ai_router() -> Router<AppState> {
    Router::new()
        .route("/", get(ai_health))
        .route("/gameai/user/access", get(game_ai_access))
        .route("/gameai/room/{room_id}/spendsummary", get(game_ai_spend))
        .route("/roomieai/user/access", get(roomie_access))
        .route("/roomieai/session/spend", put(roomie_spend))
        .route("/roomieai/user/facts", get(roomie_facts))
        .route("/roomieai/user/processconversation", post(roomie_process))
        .route("/makerai/user/access", get(maker_ai_access))
        .route("/makerai/user/balances", get(maker_ai_balances))
        .route("/roomieai/chat", post(roomie_chat))
        .route("/roomieai/describeimagefile", post(roomie_describe))
        .route("/realtime-session/create", post(realtime_create))
        .route("/realtime-session/logs", post(realtime_logs))
        .route(
            "/roomieai/key",
            get(roomie_key_get)
                .put(roomie_key_put)
                .delete(roomie_key_delete),
        )
        .route("/openapi.json", get(ai_openapi))
}

#[allow(dead_code)]
fn _unused(_: Bytes) {}

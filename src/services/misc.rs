use axum::{
    Json, Router,
    body::Bytes,
    extract::{
        FromRequestParts, Request, State,
        ws::{Message, WebSocket, WebSocketUpgrade},
    },
    http::{HeaderMap, StatusCode, Uri, header},
    response::{IntoResponse, Response},
    routing::{delete, get, post, put},
};
use futures_util::{SinkExt, StreamExt};
use rusqlite::params;
use serde_json::{Value, json};
use tokio::sync::mpsc;

use crate::{
    auth::{optional_claims, require_claims, verify_jwt},
    error::{ApiError, ApiResult},
    hub::{
        RECORD_SEPARATOR, build_notification_payload, completion_error_frame, completion_frame,
        invocation_frame, notification_frame, ping_frame,
    },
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

fn hub_claims(
    state: &AppState,
    headers: &HeaderMap,
    query: Option<&str>,
) -> Option<crate::auth::TokenClaims> {
    if let Some(claims) = optional_claims(state, headers) {
        return Some(claims);
    }
    let token = query_get(query, "access_token")?;
    let value = verify_jwt(&token, &state.config.jwt_secret)?;
    serde_json::from_value(value).ok()
}

async fn hub_socket(State(state): State<AppState>, req: Request) -> Response {
    let upgrade = req
        .headers()
        .get(header::UPGRADE)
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
    let query = req.uri().query().map(str::to_string);
    let Some(claims) = hub_claims(&state, req.headers(), query.as_deref()) else {
        return (
            StatusCode::UNAUTHORIZED,
            Json(json!({ "error": "Unauthorized" })),
        )
            .into_response();
    };
    let Some(player_id) = claims.account_id() else {
        return (
            StatusCode::UNAUTHORIZED,
            Json(json!({ "error": "Unauthorized" })),
        )
            .into_response();
    };
    let connection_id = query_get(query.as_deref(), "id")
        .filter(|id| !id.is_empty())
        .unwrap_or_else(|| uuid::Uuid::new_v4().to_string());
    let mut parts = req.into_parts().0;
    let ws = match WebSocketUpgrade::from_request_parts(&mut parts, &state).await {
        Ok(ws) => ws,
        Err(rejection) => return rejection.into_response(),
    };
    ws.on_upgrade(move |socket| hub_connection(socket, state, connection_id, player_id))
}

async fn hub_connection(socket: WebSocket, state: AppState, connection_id: String, player_id: i64) {
    let (mut sink, mut stream) = socket.split();
    let (tx, mut rx) = mpsc::unbounded_channel::<String>();
    let mut registered = false;
    let mut handshake_done = false;
    let mut input = String::new();

    loop {
        tokio::select! {
            incoming = stream.next() => {
                let Some(Ok(message)) = incoming else { break; };
                let text = match message {
                    Message::Text(text) => text.to_string(),
                    Message::Binary(bytes) => String::from_utf8_lossy(&bytes).into_owned(),
                    Message::Ping(payload) => {
                        if sink.send(Message::Pong(payload)).await.is_err() { break; }
                        continue;
                    }
                    Message::Close(_) => break,
                    Message::Pong(_) => continue,
                };
                input.push_str(&text);
                let mut should_close = false;
                while let Some(pos) = input.find(RECORD_SEPARATOR) {
                    let record: String = input.drain(..=pos).collect();
                    let record = &record[..record.len() - 1];
                    if record.is_empty() { continue; }
                    if !handshake_done {
                        let protocol = serde_json::from_str::<Value>(record)
                            .ok()
                            .and_then(|value| value.get("protocol").and_then(Value::as_str).map(str::to_owned))
                            .unwrap_or_else(|| "json".to_string());
                        if protocol != "json" {
                            let error = format!(
                                "{}{}",
                                json!({ "error": format!("Unsupported protocol '{protocol}'") }),
                                RECORD_SEPARATOR
                            );
                            let _ = sink.send(Message::Text(error.into())).await;
                            let _ = sink.close().await;
                            should_close = true;
                            break;
                        }
                        state.hub.register(connection_id.clone(), player_id, tx.clone()).await;
                        registered = true;
                        handshake_done = true;
                        let handshake = format!("{{}}{RECORD_SEPARATOR}");
                        if sink.send(Message::Text(handshake.into())).await.is_err() {
                            should_close = true;
                            break;
                        }
                        if sink.send(Message::Text(invocation_frame("OnConnect", json!([])).into())).await.is_err() {
                            should_close = true;
                            break;
                        }
                        for payload in state.hub.take_pending(player_id).await {
                            if sink.send(Message::Text(notification_frame(&payload).into())).await.is_err() {
                                should_close = true;
                                break;
                            }
                        }
                        if should_close { break; }
                        continue;
                    }
                    let Ok(message) = serde_json::from_str::<Value>(record) else { continue; };
                    match message.get("type").and_then(Value::as_u64).unwrap_or(0) {
                        1 => {
                            for frame in handle_hub_invocation(&state, &connection_id, &message).await {
                                if sink.send(Message::Text(frame.into())).await.is_err() {
                                    should_close = true;
                                    break;
                                }
                            }
                        }
                        6 => {
                            if sink.send(Message::Text(ping_frame().into())).await.is_err() {
                                should_close = true;
                            }
                        }
                        7 => should_close = true,
                        _ => {}
                    }
                    if should_close { break; }
                }
                if should_close { break; }
            }
            event = rx.recv() => {
                match event {
                    Some(frame) => {
                        if sink.send(Message::Text(frame.into())).await.is_err() { break; }
                    }
                    None => break,
                }
            }
        }
    }
    if registered {
        state.hub.unregister(&connection_id).await;
    }
}

fn parse_player_ids(arguments: &[Value]) -> Option<Vec<i64>> {
    if arguments.is_empty() {
        return Some(Vec::new());
    }
    let first = &arguments[0];
    let candidate: Vec<Value> = if let Some(obj) = first.as_object() {
        match obj
            .get("playerIds")
            .or_else(|| obj.get("PlayerIds"))
            .or_else(|| obj.get("playerIDs"))
        {
            Some(Value::Array(items)) => items.clone(),
            Some(_) | None => return None,
        }
    } else if let Some(items) = first.as_array() {
        items.clone()
    } else {
        arguments.to_vec()
    };
    let mut out = Vec::new();
    for value in &candidate {
        let parsed = match value {
            Value::Number(number) => number.as_i64(),
            Value::String(text) => text.trim().parse::<i64>().ok(),
            _ => None,
        };
        if let Some(id) = parsed {
            out.push(id);
        }
    }
    if out.is_empty() && !candidate.is_empty() {
        return None;
    }
    Some(out)
}

async fn handle_hub_invocation(
    state: &AppState,
    connection_id: &str,
    message: &Value,
) -> Vec<String> {
    let Some(target) = message.get("target").and_then(Value::as_str) else {
        return Vec::new();
    };
    let invocation_id = message.get("invocationId").and_then(Value::as_str);
    let arguments: Vec<Value> = message
        .get("arguments")
        .and_then(Value::as_array)
        .cloned()
        .unwrap_or_default();
    let mut frames = Vec::new();
    match target {
        "SubscribeTo" | "UnsubscribeFrom" => {
            let channels = arguments
                .first()
                .and_then(Value::as_object)
                .and_then(|obj| obj.get("Channels").or_else(|| obj.get("channels")))
                .and_then(Value::as_array);
            let valid = channels
                .map(|items| {
                    items.len() <= 128
                        && items.iter().all(|item| {
                            item.as_str()
                                .map(|channel| !channel.is_empty() && channel.len() <= 256)
                                .unwrap_or(false)
                        })
                })
                .unwrap_or(false);
            if !valid {
                if let Some(id) = invocation_id {
                    frames.push(completion_error_frame(id, "Invalid channel subscriptions."));
                }
            } else {
                let channels: Vec<String> = channels
                    .map(|items| {
                        items
                            .iter()
                            .filter_map(Value::as_str)
                            .map(str::to_owned)
                            .collect()
                    })
                    .unwrap_or_default();
                match state
                    .hub
                    .update_channels(connection_id, &channels, target == "SubscribeTo")
                    .await
                {
                    Ok(()) => {
                        if let Some(id) = invocation_id {
                            frames.push(completion_frame(id, Value::Null));
                        }
                    }
                    Err(error) => {
                        if let Some(id) = invocation_id {
                            frames.push(completion_error_frame(id, error));
                        }
                    }
                }
            }
        }
        "SubscribeToPlayers" => {
            if let Some(player_ids) = parse_player_ids(&arguments) {
                for payload in state.hub.set_subscriptions(connection_id, player_ids).await {
                    frames.push(notification_frame(&payload));
                }
            }
            if let Some(id) = invocation_id {
                frames.push(completion_frame(id, Value::Null));
            }
        }
        "GetSubscriptions" => {
            if let Some(id) = invocation_id {
                let players = state.hub.subscriptions(connection_id).await;
                frames.push(completion_frame(id, json!(players)));
            }
        }
        _ => {
            if let Some(id) = invocation_id {
                frames.push(completion_error_frame(
                    id,
                    &format!("Unknown method '{target}'"),
                ));
            }
        }
    }
    frames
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
    drop(conn);
    let payload = build_notification_payload(notification_type, &data);
    let delivered = state.hub.deliver_to_player(player_id, &payload).await;
    let queued = delivered == 0;
    if queued {
        state.hub.queue_pending(player_id, payload).await;
    }
    ok(json!({ "success": true, "queued": queued, "delivered": delivered, "notificationId": id }))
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
    let payload = build_notification_payload(notification_type, &data);
    let stored = json!({ "notificationType": notification_type, "data": data }).to_string();
    {
        let conn = state.db.lock().await;
        conn.execute(
            "INSERT INTO notifications (account_id, data, read, created_at)
             SELECT account_id, ?1, 0, ?2 FROM accounts WHERE account_id > 0",
            params![stored, now_secs()],
        )?;
    }
    let delivered = state.hub.broadcast(&payload).await;
    ok(json!({ "success": true, "queued": false, "delivered": delivered }))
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
    ok(state.hub.inspect().await)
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
    let hub_cleared = state.hub.clear_pending(player_id).await;
    let conn = state.db.lock().await;
    let db_cleared = match player_id {
        Some(id) => conn.execute(
            "DELETE FROM notifications WHERE account_id = ?1 AND read = 0",
            params![id],
        )?,
        None => conn.execute("DELETE FROM notifications WHERE read = 0", [])?,
    };
    ok(json!({ "success": true, "cleared": db_cleared + hub_cleared }))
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

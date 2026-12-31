use axum::{
    Router,
    body::Bytes,
    extract::{Path, State},
    http::{HeaderMap, StatusCode, Uri, header},
    response::IntoResponse,
    routing::get,
};
use rusqlite::params;
use serde_json::{Value, json};

use crate::{
    auth::optional_claims,
    error::{ApiError, ApiResult},
    state::AppState,
    util::{form_first, now_iso, ok, parse_form_like, query_get},
};

const DEFAULT_COMMENT_COUNT: i64 = 100;
const MAX_COMMENT_COUNT: i64 = 500;
const MAX_COMMENT_LENGTH: usize = 256;

fn comment_dto(data: &Value) -> Value {
    json!({
        "CommentId": data.get("CommentId").and_then(Value::as_i64).unwrap_or(0),
        "RoomId": data.get("RoomId").and_then(Value::as_i64).unwrap_or(0),
        "SubRoomId": data.get("SubRoomId").and_then(Value::as_i64).unwrap_or(0),
        "AccountId": data.get("AccountId").and_then(Value::as_i64).unwrap_or(0),
        "CreatedAt": data.get("CreatedAt").and_then(Value::as_str).unwrap_or(""),
        "Message": data.get("Message").and_then(Value::as_str).unwrap_or(""),
        "Style": data.get("Style").and_then(Value::as_i64).unwrap_or(0),
        "Unread": true,
        "PositionX": data.get("PositionX").and_then(Value::as_f64).unwrap_or(0.0),
        "PositionY": data.get("PositionY").and_then(Value::as_f64).unwrap_or(0.0),
        "PositionZ": data.get("PositionZ").and_then(Value::as_f64).unwrap_or(0.0),
    })
}

async fn health() -> axum::Json<Value> {
    axum::Json(json!({ "service": "roomcomments", "status": "ok" }))
}

async fn get_comments(
    State(state): State<AppState>,
    Path(room_id): Path<String>,
    uri: Uri,
) -> ApiResult {
    let Ok(room_id) = room_id.parse::<i64>() else {
        return ok(Vec::<Value>::new());
    };
    let count = query_get(uri.query(), "count")
        .and_then(|v| v.parse::<i64>().ok())
        .map(|v| v.clamp(1, MAX_COMMENT_COUNT))
        .unwrap_or(DEFAULT_COMMENT_COUNT);
    let min_id = query_get(uri.query(), "minId")
        .and_then(|v| v.parse::<i64>().ok())
        .unwrap_or(-1);
    let sub_room_id = query_get(uri.query(), "subRoomId").and_then(|v| v.parse::<i64>().ok());
    let conn = state.db.lock().await;
    let mut stmt = conn.prepare(
        "SELECT comment_id, data FROM room_comments
         WHERE room_id = ?1 AND comment_id > ?2
           AND (?3 IS NULL OR CAST(json_extract(data, '$.SubRoomId') AS INTEGER) = ?3)
         ORDER BY comment_id DESC LIMIT ?4",
    )?;
    let rows = stmt.query_map(params![room_id, min_id, sub_room_id, count], |row| {
        Ok((row.get::<_, i64>(0)?, row.get::<_, String>(1)?))
    })?;
    let mut out = Vec::new();
    for row in rows {
        let (comment_id, raw) = row?;
        if let Ok(mut value) = serde_json::from_str::<Value>(&raw) {
            if let Some(obj) = value.as_object_mut() {
                obj.insert("CommentId".into(), json!(comment_id));
            }
            out.push(comment_dto(&value));
        }
    }
    ok(out)
}

async fn create_comment(
    State(state): State<AppState>,
    Path(room_id): Path<String>,
    headers: HeaderMap,
    body: Bytes,
) -> ApiResult {
    let Some(claims) = optional_claims(&state, &headers) else {
        return Err(ApiError::new(StatusCode::UNAUTHORIZED, ""));
    };
    let Some(account_id) = claims.account_id() else {
        return Err(ApiError::new(StatusCode::UNAUTHORIZED, ""));
    };
    let Ok(room_id) = room_id.parse::<i64>() else {
        return Err(ApiError::new(StatusCode::BAD_REQUEST, ""));
    };
    let fields = parse_form_like(
        headers
            .get(header::CONTENT_TYPE)
            .and_then(|v| v.to_str().ok()),
        &body,
    )
    .unwrap_or_default();
    let Some(sub_room_id) = form_first(&fields, "subRoomId").and_then(|v| v.parse::<i64>().ok())
    else {
        return Err(ApiError::new(StatusCode::BAD_REQUEST, ""));
    };
    let message: String = form_first(&fields, "message")
        .unwrap_or_default()
        .trim()
        .chars()
        .take(MAX_COMMENT_LENGTH)
        .collect();
    if message.is_empty() {
        return Err(ApiError::new(StatusCode::BAD_REQUEST, ""));
    }
    let style = form_first(&fields, "style")
        .and_then(|v| v.parse::<i64>().ok())
        .unwrap_or(0);
    let float = |name: &str| {
        form_first(&fields, name)
            .and_then(|v| v.parse::<f64>().ok())
            .unwrap_or(0.0)
    };
    let created_at = now_iso();
    let data = json!({
        "RoomId": room_id,
        "SubRoomId": sub_room_id,
        "AccountId": account_id,
        "CreatedAt": created_at,
        "Message": message,
        "Style": style,
        "PositionX": float("positionX"),
        "PositionY": float("positionY"),
        "PositionZ": float("positionZ"),
    });
    let conn = state.db.lock().await;
    conn.execute(
        "INSERT INTO room_comments (room_id, account_id, data, created_at) VALUES (?1, ?2, ?3, ?4)",
        params![room_id, account_id, data.to_string(), created_at],
    )?;
    let comment_id = conn.last_insert_rowid();
    let mut data = data;
    data.as_object_mut()
        .expect("object")
        .insert("CommentId".into(), json!(comment_id));
    ok(comment_dto(&data))
}

async fn openapi() -> ApiResult {
    ok(json!({
        "openapi": "3.1.0",
        "info": { "title": "recflare roomcomments (Rust)", "version": env!("CARGO_PKG_VERSION") },
        "paths": {}
    }))
}

pub fn router() -> Router<AppState> {
    Router::new()
        .route("/", get(health))
        .route("/comments/get/{room_id}", get(get_comments))
        .route(
            "/comments/create/{room_id}",
            axum::routing::post(create_comment),
        )
        .route("/openapi.json", get(openapi))
}

use axum::{
    Router,
    body::Bytes,
    extract::State,
    http::{HeaderMap, Method, StatusCode, Uri, header},
    response::IntoResponse,
    routing::get,
};
use rusqlite::params;
use serde_json::{Value, json};

use crate::{
    auth::{optional_claims, require_claims},
    error::{ApiError, ApiResult},
    state::AppState,
    util::{form_first, ok, parse_form_like, query_get},
};

const DEFAULTS: [(&str, &str); 3] = [
    ("Recroom.OOBE", "77"),
    ("TUTORIAL_COMPLETE_MASK", "11"),
    ("FIRST_TIME_IN_FLAGS", "0"),
];

fn ignored_key(key: &str) -> bool {
    key == "MakerPenSessionCount" || key.starts_with("Growth.YIR.")
}

fn player_id(state: &AppState, headers: &HeaderMap) -> Result<i64, ApiError> {
    let claims = optional_claims(state, headers)
        .ok_or_else(|| ApiError::new(StatusCode::UNAUTHORIZED, ""))?;
    claims
        .account_id()
        .ok_or_else(|| ApiError::new(StatusCode::UNAUTHORIZED, ""))
}

async fn health() -> axum::Json<Value> {
    axum::Json(json!({ "service": "playersettings", "status": "ok" }))
}

async fn get_settings(State(state): State<AppState>, headers: HeaderMap) -> ApiResult {
    let id = player_id(&state, &headers)?;
    let conn = state.db.lock().await;
    let mut stmt = conn.prepare(
        "SELECT key, value FROM player_settings WHERE account_id = ?1 ORDER BY rowid ASC",
    )?;
    let mut entries: Vec<(String, String)> = stmt
        .query_map(params![id], |row| Ok((row.get(0)?, row.get(1)?)))?
        .collect::<Result<_, _>>()?;
    drop(stmt);
    if entries.is_empty() {
        for (key, value) in DEFAULTS {
            conn.execute(
                "INSERT OR IGNORE INTO player_settings (account_id, key, value) VALUES (?1, ?2, ?3)",
                params![id, key, value],
            )?;
            entries.push((key.to_string(), value.to_string()));
        }
    }
    let out: Vec<Value> = entries
        .into_iter()
        .map(|(key, value)| json!({ "PlayerId": id, "Key": key, "Value": value }))
        .collect();
    ok(out)
}

fn parse_write_pairs(content_type: Option<&str>, body: &[u8]) -> Vec<(String, String)> {
    let ct = content_type.unwrap_or("").to_ascii_lowercase();
    if ct.contains("application/json") {
        let Ok(value) = serde_json::from_slice::<Value>(body) else {
            return Vec::new();
        };
        let list: Vec<Value> = match value {
            Value::Array(items) => items,
            Value::Object(_) => vec![value],
            _ => Vec::new(),
        };
        let mut out = Vec::new();
        for item in list {
            let Some(obj) = item.as_object() else {
                continue;
            };
            let key = obj
                .get("key")
                .or_else(|| obj.get("Key"))
                .and_then(Value::as_str)
                .unwrap_or("");
            if key.is_empty() {
                continue;
            }
            let value = obj.get("value").or_else(|| obj.get("Value"));
            let text = match value {
                Some(Value::String(s)) => s.clone(),
                Some(Value::Number(n)) => n.to_string(),
                Some(Value::Bool(b)) => b.to_string(),
                _ => String::new(),
            };
            out.push((key.to_string(), text));
        }
        out
    } else {
        let text = String::from_utf8_lossy(body);
        let fields = parse_form_like(Some(&ct), &[]).unwrap_or_default();
        let _ = fields;
        let mut out = Vec::new();
        let pairs = crate::util::query_pairs(Some(text.trim()));
        // Form encoding sends one key/value. Repeated key fields are accepted too.
        let keys: Vec<String> = pairs
            .iter()
            .filter(|(k, _)| k.eq_ignore_ascii_case("key"))
            .map(|(_, v)| v.clone())
            .collect();
        let values: Vec<String> = pairs
            .iter()
            .filter(|(k, _)| k.eq_ignore_ascii_case("value"))
            .map(|(_, v)| v.clone())
            .collect();
        if keys.is_empty() {
            return out;
        }
        for (i, key) in keys.into_iter().enumerate() {
            if !key.is_empty() {
                out.push((key, values.get(i).cloned().unwrap_or_default()));
            }
        }
        out
    }
}

async fn put_settings(State(state): State<AppState>, headers: HeaderMap, body: Bytes) -> ApiResult {
    let id = player_id(&state, &headers)?;
    let ct = headers
        .get(header::CONTENT_TYPE)
        .and_then(|v| v.to_str().ok());
    let incoming: Vec<(String, String)> = parse_write_pairs(ct, &body)
        .into_iter()
        .filter(|(key, _)| !ignored_key(key))
        .collect();
    if incoming.is_empty() {
        return Ok(StatusCode::OK.into_response());
    }
    let conn = state.db.lock().await;
    for (key, value) in incoming {
        conn.execute(
            "INSERT INTO player_settings (account_id, key, value) VALUES (?1, ?2, ?3)
             ON CONFLICT(account_id, key) DO UPDATE SET value = excluded.value",
            params![id, key, value],
        )?;
    }
    Ok(StatusCode::OK.into_response())
}

fn parse_delete_keys(content_type: Option<&str>, body: &[u8], uri: &Uri) -> Vec<String> {
    let ct = content_type.unwrap_or("").to_ascii_lowercase();
    let mut out = Vec::new();
    if ct.contains("application/json") {
        if let Ok(value) = serde_json::from_slice::<Value>(body) {
            let list: Vec<Value> = match value {
                Value::Array(items) => items,
                other => vec![other],
            };
            for item in list {
                let key = match item {
                    Value::String(s) => s,
                    Value::Object(obj) => obj
                        .get("key")
                        .or_else(|| obj.get("Key"))
                        .and_then(Value::as_str)
                        .unwrap_or("")
                        .to_string(),
                    _ => String::new(),
                };
                if !key.is_empty() {
                    out.push(key);
                }
            }
        }
    } else {
        let text = String::from_utf8_lossy(body);
        if !text.trim().is_empty() {
            for (k, v) in crate::util::query_pairs(Some(text.trim())) {
                if k.eq_ignore_ascii_case("key") && !v.is_empty() {
                    out.push(v);
                }
            }
        }
    }
    if out.is_empty() {
        if let Some(key) = query_get(uri.query(), "key") {
            if !key.is_empty() {
                out.push(key);
            }
        }
    }
    out
}

async fn delete_settings(
    State(state): State<AppState>,
    headers: HeaderMap,
    uri: Uri,
    body: Bytes,
) -> ApiResult {
    let id = player_id(&state, &headers)?;
    let ct = headers
        .get(header::CONTENT_TYPE)
        .and_then(|v| v.to_str().ok());
    let keys = parse_delete_keys(ct, &body, &uri);
    if keys.is_empty() {
        return Ok(StatusCode::OK.into_response());
    }
    let mut conn = state.db.lock().await;
    let tx = conn.transaction()?;
    for key in keys {
        tx.execute(
            "DELETE FROM player_settings WHERE account_id = ?1 AND key = ?2",
            params![id, key],
        )?;
    }
    tx.commit()?;
    Ok(StatusCode::OK.into_response())
}

async fn openapi() -> ApiResult {
    ok(json!({
        "openapi": "3.1.0",
        "info": { "title": "recflare playersettings (Rust)", "version": env!("CARGO_PKG_VERSION") },
        "paths": {
            "/": { "get": { "summary": "Health check" } },
            "/playersettings": {
                "get": { "summary": "The player's settings" },
                "put": { "summary": "Write the player's settings" },
                "delete": { "summary": "Delete a player setting" }
            }
        }
    }))
}

pub fn router() -> Router<AppState> {
    Router::new()
        .route("/", get(health))
        .route(
            "/playersettings",
            get(get_settings).put(put_settings).delete(delete_settings),
        )
        .route("/openapi.json", get(openapi))
}

// `Method` is imported only so the DELETE body with no content type matches the
// upstream handler signature without an extractor conflict.
const _: Option<Method> = None;

use axum::{
    Json, Router,
    body::Bytes,
    extract::{Path, State},
    http::{HeaderMap, StatusCode, header},
    response::{IntoResponse, Response},
    routing::{get, post},
};
use rand::Rng;
use rusqlite::{OptionalExtension, params};
use serde_json::{Value, json};

use crate::{
    auth::require_claims,
    error::{ApiError, ApiResult},
    state::AppState,
    util::{form_first, now_secs, ok, parse_form_like},
};

const CODE_ALPHABET: &[u8] = b"ABCDEFGHJKMNPQRSTUVWXYZ23456789";
const CODE_LENGTH: usize = 6;
const MAX_VALID_HOURS: i64 = 87_600;

fn random_code() -> String {
    let mut rng = rand::rng();
    let mut out = String::with_capacity(CODE_LENGTH);
    for _ in 0..CODE_LENGTH {
        let idx = rng.random_range(0..CODE_ALPHABET.len());
        out.push(CODE_ALPHABET[idx] as char);
    }
    out
}

fn base_response(text: &'static str) -> Response {
    ([(header::CONTENT_TYPE, "text/plain; charset=utf-8")], text).into_response()
}

async fn health() -> Response {
    base_response("hello, world!")
}

async fn create_link(State(state): State<AppState>, headers: HeaderMap, body: Bytes) -> ApiResult {
    let claims = require_claims(&state, &headers).map_err(|_| ApiError::unauthorized())?;
    let account_id = claims
        .account_id()
        .ok_or_else(|| ApiError::unauthorized())?;
    let fields = parse_form_like(
        headers
            .get(header::CONTENT_TYPE)
            .and_then(|v| v.to_str().ok()),
        &body,
    )?;
    let parse_int = |key: &str| -> Option<i64> {
        form_first(&fields, key).and_then(|v| {
            let v = v.trim().to_string();
            v.parse::<i64>().ok()
        })
    };
    let code_type =
        parse_int("codeType").ok_or_else(|| ApiError::bad_request("codeType is required"))?;
    let valid_hours = parse_int("validHours");
    let valid_hours = match valid_hours {
        Some(h) if h > 0 && h <= MAX_VALID_HOURS => h,
        _ => {
            return Err(ApiError::bad_request(
                "validHours must be a positive number of hours",
            ));
        }
    };
    let extra_data_id = parse_int("extraDataId");
    let data = form_first(&fields, "data");

    let now = chrono::Utc::now();
    let created_at = now.to_rfc3339_opts(chrono::SecondsFormat::Millis, true);
    let expires_at = (now + chrono::Duration::hours(valid_hours))
        .to_rfc3339_opts(chrono::SecondsFormat::Millis, true);
    let stored = json!({
        "creator_account_id": account_id,
        "code_type": code_type,
        "extra_data_id": extra_data_id,
        "data": data,
        "valid_hours": valid_hours,
        "created_at": created_at,
        "expires_at": expires_at,
    });

    let conn = state.db.lock().await;
    let mut code = String::new();
    for _ in 0..8 {
        let candidate = random_code();
        let inserted = conn.execute(
            "INSERT INTO action_links (code, data, created_at) VALUES (?1, ?2, ?3) ON CONFLICT(code) DO NOTHING",
            params![candidate, stored.to_string(), now_secs()],
        )?;
        if inserted > 0 {
            code = candidate;
            break;
        }
    }
    if code.is_empty() {
        return Err(ApiError::internal("could not allocate a link code"));
    }
    drop(conn);
    let url = format!("{}/?a={code}", state.config.public_url);
    ok(json!(url))
}

async fn get_link(
    State(state): State<AppState>,
    Path(code): Path<String>,
) -> Result<Response, ApiError> {
    let code = code.trim().to_ascii_uppercase();
    let stored: Option<String> = {
        let conn = state.db.lock().await;
        conn.query_row(
            "SELECT data FROM action_links WHERE code = ?1",
            params![code],
            |row| row.get(0),
        )
        .optional()?
    };
    let Some(stored) = stored else {
        return Ok(StatusCode::NOT_FOUND.into_response());
    };
    let value: Value = serde_json::from_str(&stored).unwrap_or(Value::Null);
    let expires_at = value
        .get("expires_at")
        .and_then(Value::as_str)
        .unwrap_or("");
    let is_valid = chrono::DateTime::parse_from_rfc3339(expires_at)
        .map(|dt| dt > chrono::Utc::now())
        .unwrap_or(false);
    Ok(Json(json!({
        "CreatorPlayerId": value.get("creator_account_id").and_then(Value::as_i64).unwrap_or(0),
        "Data": value.get("data").cloned().unwrap_or(Value::Null),
        "IsValid": is_valid,
    }))
    .into_response())
}

async fn openapi() -> ApiResult {
    ok(json!({
        "openapi": "3.1.0",
        "info": { "title": "recflare link (Rust)", "version": env!("CARGO_PKG_VERSION") },
        "paths": {}
    }))
}

pub fn router() -> Router<AppState> {
    Router::new()
        .route("/", get(health))
        .route("/actionlink", post(create_link))
        .route("/actionlink/{code}", get(get_link))
        .route("/openapi.json", get(openapi))
}

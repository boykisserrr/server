use axum::{
    Json, Router,
    body::{Body, Bytes},
    extract::{Path, State},
    http::{HeaderMap, StatusCode, header},
    response::{IntoResponse, Response},
    routing::get,
};
use rusqlite::{OptionalExtension, params};
use serde_json::{Value, json};
use sha2::{Digest, Sha256};

use crate::{
    error::{ApiError, ApiResult},
    state::AppState,
    util::{now_secs, ok},
};

pub(crate) const CDN_CACHE_CONTROL: &str = "public, max-age=2592000";
const NO_EXECUTE_CSP: &str = "default-src 'none'; sandbox";

const TIP_DATA: &[u8] = include_bytes!("../../assets/media/cdn/loading-screen-tip-data.json");
const RRPLUS_CONFIG: &[u8] = include_bytes!("../../assets/media/cdn/config/RRPlusConfig_v3.json");
const SKU_CONFIG: &[u8] = include_bytes!("../../assets/media/cdn/config/SkuConfig_v1.json");
const AVATAR_EFFECT_CONFIG: &[u8] =
    include_bytes!("../../assets/media/cdn/config/AvatarEffectConfig_v3.json");
const GUID_CONFIG: &[u8] =
    include_bytes!("../../assets/media/cdn/config/1b057e6e-979d-4f30-8856-a386f77c90da");

/// Create local bookkeeping tables shared by `storage`, `cdn`, and `img`.
pub(crate) fn ensure_media_tables(conn: &rusqlite::Connection) -> rusqlite::Result<()> {
    conn.execute_batch(
        r#"
        CREATE TABLE IF NOT EXISTS media_files (
            file_id INTEGER PRIMARY KEY AUTOINCREMENT,
            key TEXT NOT NULL,
            player_id INTEGER NOT NULL,
            kind TEXT NOT NULL,
            filename TEXT NOT NULL,
            content_type TEXT NOT NULL,
            size INTEGER,
            created_at TEXT NOT NULL,
            deleted_at TEXT
        );
        CREATE INDEX IF NOT EXISTS idx_media_files_player ON media_files(player_id, deleted_at);
        CREATE INDEX IF NOT EXISTS idx_media_files_key ON media_files(key);
        "#,
    )
}

/// Persist bytes in the local content store, replacing any existing object at the key.
pub(crate) async fn store_file(
    state: &AppState,
    key: &str,
    content_type: &str,
    bytes: &[u8],
) -> Result<(), ApiError> {
    let conn = state.db.lock().await;
    conn.execute(
        "INSERT INTO files (file_key, content_type, data, created_at) VALUES (?1, ?2, ?3, ?4)
         ON CONFLICT(file_key) DO UPDATE SET content_type = excluded.content_type, data = excluded.data, created_at = excluded.created_at",
        params![key, content_type, bytes, now_secs()],
    )?;
    Ok(())
}

/// Read a stored object by full key.
pub(crate) async fn read_file(
    state: &AppState,
    key: &str,
) -> Result<Option<(Vec<u8>, String)>, ApiError> {
    let conn = state.db.lock().await;
    let row: Option<(Vec<u8>, String)> = conn
        .query_row(
            "SELECT data, content_type FROM files WHERE file_key = ?1",
            params![key],
            |row| Ok((row.get(0)?, row.get(1)?)),
        )
        .optional()?;
    Ok(row)
}

pub(crate) async fn delete_file(state: &AppState, key: &str) -> Result<bool, ApiError> {
    let conn = state.db.lock().await;
    Ok(conn.execute("DELETE FROM files WHERE file_key = ?1", params![key])? > 0)
}

fn etag_for(bytes: &[u8]) -> String {
    let digest = Sha256::digest(bytes);
    let hex: String = digest.iter().take(16).map(|b| format!("{b:02x}")).collect();
    format!("\"{hex}\"")
}

enum RangeRead {
    Full,
    Partial(usize, usize),
    Unsatisfiable,
}

fn parse_range(value: Option<&str>, len: usize) -> RangeRead {
    let Some(value) = value else {
        return RangeRead::Full;
    };
    let Some(spec) = value.trim().strip_prefix("bytes=") else {
        return RangeRead::Full;
    };
    // Only a single range is supported; a multi-range request falls back to the whole body.
    let Some(first) = spec.split(',').next() else {
        return RangeRead::Full;
    };
    let Some((start_s, end_s)) = first.trim().split_once('-') else {
        return RangeRead::Full;
    };
    if len == 0 {
        return RangeRead::Unsatisfiable;
    }
    if start_s.is_empty() {
        // Suffix range: last N bytes.
        let Ok(suffix) = end_s.trim().parse::<usize>() else {
            return RangeRead::Full;
        };
        if suffix == 0 {
            return RangeRead::Unsatisfiable;
        }
        let start = len.saturating_sub(suffix);
        return RangeRead::Partial(start, len - 1);
    }
    let Ok(start) = start_s.trim().parse::<usize>() else {
        return RangeRead::Full;
    };
    if start >= len {
        return RangeRead::Unsatisfiable;
    }
    let end = if end_s.trim().is_empty() {
        len - 1
    } else {
        match end_s.trim().parse::<usize>() {
            Ok(e) if e >= start => e.min(len - 1),
            Ok(_) => return RangeRead::Full,
            Err(_) => return RangeRead::Full,
        }
    };
    RangeRead::Partial(start, end)
}

/// Build a binary response honoring conditional GET and byte ranges.
pub(crate) fn serve_bytes(
    bytes: &[u8],
    content_type: &str,
    headers: &HeaderMap,
    force_octet_stream: bool,
    cache_control: &'static str,
) -> Result<Response, ApiError> {
    let etag = etag_for(bytes);
    let if_none_match = headers
        .get(header::IF_NONE_MATCH)
        .and_then(|v| v.to_str().ok())
        .map(|v| v.trim().trim_matches('"').to_string());
    let matched = if_none_match
        .as_deref()
        .map(|v| v == etag.trim_matches('"') || v == "*")
        .unwrap_or(false);

    let response_type = if force_octet_stream {
        "application/octet-stream"
    } else {
        content_type
    };

    if matched {
        let builder = Response::builder()
            .status(StatusCode::NOT_MODIFIED)
            .header(header::ETAG, etag)
            .header(header::CACHE_CONTROL, cache_control)
            .header("x-content-type-options", "nosniff")
            .header("content-security-policy", NO_EXECUTE_CSP)
            .header(header::ACCESS_CONTROL_ALLOW_ORIGIN, "*");
        return builder
            .body(Body::empty())
            .map_err(|e| ApiError::internal(e.to_string()));
    }

    let range = parse_range(
        headers.get(header::RANGE).and_then(|v| v.to_str().ok()),
        bytes.len(),
    );
    let (status, body_slice, content_range) = match range {
        RangeRead::Full => (StatusCode::OK, bytes, None),
        RangeRead::Partial(start, end) => (
            StatusCode::PARTIAL_CONTENT,
            &bytes[start..=end],
            Some(format!("bytes {start}-{end}/{}", bytes.len())),
        ),
        RangeRead::Unsatisfiable => {
            let response = Response::builder()
                .status(StatusCode::RANGE_NOT_SATISFIABLE)
                .header(header::CONTENT_RANGE, format!("bytes */{}", bytes.len()))
                .header(header::ACCEPT_RANGES, "bytes")
                .body(Body::empty())
                .map_err(|e| ApiError::internal(e.to_string()))?;
            return Ok(response);
        }
    };

    let mut builder = Response::builder()
        .status(status)
        .header(header::CONTENT_TYPE, response_type)
        .header(header::CONTENT_LENGTH, body_slice.len().to_string())
        .header(header::ETAG, etag)
        .header(header::ACCEPT_RANGES, "bytes")
        .header(header::CACHE_CONTROL, cache_control)
        .header("x-content-type-options", "nosniff")
        .header("content-security-policy", NO_EXECUTE_CSP)
        .header(header::ACCESS_CONTROL_ALLOW_ORIGIN, "*");
    if let Some(range) = content_range {
        builder = builder.header(header::CONTENT_RANGE, range);
    }
    builder
        .body(Body::from(body_slice.to_vec()))
        .map_err(|e| ApiError::internal(e.to_string()))
}

async fn health() -> Json<Value> {
    Json(json!({ "service": "cdn", "status": "ok" }))
}

async fn loading_tips(headers: HeaderMap) -> Result<Response, ApiError> {
    serve_bytes(
        TIP_DATA,
        "application/json",
        &headers,
        false,
        CDN_CACHE_CONTROL,
    )
}

async fn serve_asset_key(
    state: &AppState,
    headers: &HeaderMap,
    full_key: &str,
    force_octet: bool,
    cache_control: &'static str,
) -> Result<Response, ApiError> {
    match read_file(state, full_key).await? {
        Some((bytes, content_type)) => {
            serve_bytes(&bytes, &content_type, headers, force_octet, cache_control)
        }
        None => Err(ApiError::not_found("not_found")),
    }
}

fn valid_rel_path(path: &str) -> bool {
    !path.is_empty() && !path.contains("..") && !path.starts_with('/') && !path.contains('\\')
}

async fn config_file(
    State(state): State<AppState>,
    headers: HeaderMap,
    Path(name): Path<String>,
) -> Result<Response, ApiError> {
    if !valid_rel_path(&name)
        || !name
            .chars()
            .all(|c| c.is_ascii_alphanumeric() || matches!(c, '.' | '_' | '-'))
    {
        return Err(ApiError::not_found("not_found"));
    }
    let candidates = if name.ends_with(".json") {
        vec![name.clone()]
    } else {
        vec![format!("{name}.json"), name.clone()]
    };
    let mut found: Option<(&[u8], &'static str)> = None;
    for candidate in &candidates {
        found = match candidate.as_str() {
            "RRPlusConfig_v3.json" => Some((RRPLUS_CONFIG, "application/json")),
            "SkuConfig_v1.json" => Some((SKU_CONFIG, "application/json")),
            "AvatarEffectConfig_v3.json" => Some((AVATAR_EFFECT_CONFIG, "application/json")),
            "1b057e6e-979d-4f30-8856-a386f77c90da" => {
                Some((GUID_CONFIG, "application/octet-stream"))
            }
            _ => None,
        };
        if found.is_some() {
            break;
        }
    }
    let Some((bytes, content_type)) = found else {
        return Err(ApiError::not_found("not_found"));
    };
    let _ = state;
    // Config files are served as stored, including a UTF-8 BOM if present.
    serve_bytes(bytes, content_type, &headers, false, CDN_CACHE_CONTROL)
}

macro_rules! asset_route {
    ($fn_name:ident, $prefix:literal, $stored_type:expr) => {
        async fn $fn_name(
            State(state): State<AppState>,
            headers: HeaderMap,
            Path(path): Path<String>,
        ) -> Result<Response, ApiError> {
            if !valid_rel_path(&path) {
                return Err(ApiError::bad_request("invalid asset key"));
            }
            let full = format!("{}/{}", $prefix, path);
            serve_asset_key(&state, &headers, &full, !$stored_type, CDN_CACHE_CONTROL).await
        }
    };
}

asset_route!(serve_sig, "sigs", false);
asset_route!(serve_room, "room", false);
asset_route!(serve_invention, "invention", false);
asset_route!(serve_data, "data", false);
asset_route!(serve_video, "video", true);
asset_route!(serve_avatar, "avatar", false);
asset_route!(serve_avatar_unity, "avatarunityasset", false);
asset_route!(serve_room_unity, "roomunityasset", false);

async fn serve_unity_asset(
    State(state): State<AppState>,
    headers: HeaderMap,
    Path(path): Path<String>,
) -> Result<Response, ApiError> {
    if !valid_rel_path(&path) {
        return Err(ApiError::bad_request("invalid asset key"));
    }
    // A Studio bundle filename can be recorded under its own key, under `unityasset/`,
    // or under `room/` for a current room build.
    for key in [
        format!("unityasset/{path}"),
        format!("room/{path}"),
        path.clone(),
    ] {
        if let Some((bytes, content_type)) = read_file(&state, &key).await? {
            return serve_bytes(&bytes, &content_type, &headers, true, CDN_CACHE_CONTROL);
        }
    }
    Err(ApiError::not_found("not_found"))
}

async fn prod_config_file(Path(name): Path<String>) -> Result<Response, ApiError> {
    if name != "AvatarEffectConfig_v3.json" {
        return Err(ApiError::not_found("not_found"));
    }
    let headers = HeaderMap::new();
    serve_bytes(
        AVATAR_EFFECT_CONFIG,
        "application/json",
        &headers,
        false,
        CDN_CACHE_CONTROL,
    )
}

async fn openapi() -> ApiResult {
    ok(json!({
        "openapi": "3.1.0",
        "info": { "title": "recflare cdn (Rust)", "version": env!("CARGO_PKG_VERSION") },
        "paths": {}
    }))
}

pub fn router() -> Router<AppState> {
    Router::new()
        .route("/", get(health))
        .route("/config/LoadingScreenTipData", get(loading_tips))
        .route("/config/Prod/{name}", get(prod_config_file))
        .route("/config/{name}", get(config_file))
        .route("/sigs/{*path}", get(serve_sig))
        .route("/room/{*path}", get(serve_room))
        .route("/invention/{*path}", get(serve_invention))
        .route("/data/{*path}", get(serve_data))
        .route("/video/{*path}", get(serve_video))
        .route("/avatar/{*path}", get(serve_avatar))
        .route("/avatarunityasset/{*path}", get(serve_avatar_unity))
        .route("/roomunityasset/{*path}", get(serve_room_unity))
        .route("/unityasset/{*path}", get(serve_unity_asset))
        .route("/openapi.json", get(openapi))
}

// `Bytes` is referenced by handlers in siblings through the same pattern; keep the import
// meaningful here without exposing it as a public API.
#[allow(dead_code)]
fn _bytes_marker(_: Bytes) -> Response {
    StatusCode::NO_CONTENT.into_response()
}

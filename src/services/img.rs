use axum::{
    Json, Router,
    extract::{Path, State},
    http::{HeaderMap, HeaderValue},
    response::Response,
    routing::get,
};
use base64::{Engine as _, engine::general_purpose::STANDARD};
use serde_json::{Value, json};

use crate::{
    error::{ApiError, ApiResult},
    services::cdn::{read_file, serve_bytes},
    state::AppState,
    util::{ok, query_get},
};

const IMG_CACHE_CONTROL: &str = "public, max-age=2592000, immutable";
const FALLBACK: &[u8] = include_bytes!("../../assets/media/img/rustrec.png");
const DEFAULT_KEY: &str = "rustrec.png";

async fn health() -> Json<Value> {
    Json(json!({ "service": "img", "status": "ok" }))
}

fn static_file(key: &str) -> Option<(&'static str, Vec<u8>)> {
    if key.is_empty() || key.contains('/') || key.contains('\\') || key.contains("..") {
        return None;
    }
    // Only the known bundled names are candidates; the directory itself is not browsable
    // through this path.
    let lower = key.to_ascii_lowercase();
    let content_type = if lower.ends_with(".jpg") || lower.ends_with(".jpeg") {
        "image/jpeg"
    } else if lower.ends_with(".png") {
        "image/png"
    } else if lower.ends_with(".gif") {
        "image/gif"
    } else if lower.ends_with(".webp") {
        "image/webp"
    } else if lower.ends_with(".svg") {
        "image/svg+xml"
    } else {
        return None;
    };
    let root = std::path::Path::new(env!("CARGO_MANIFEST_DIR")).join("assets/media/img");
    let path = root.join(key);
    if path.parent() != Some(root.as_path()) {
        return None;
    }
    std::fs::read(&path).ok().map(|bytes| (content_type, bytes))
}

fn stored_content_type(ct: &str) -> Option<&'static str> {
    match ct
        .split(';')
        .next()
        .unwrap_or("")
        .trim()
        .to_ascii_lowercase()
        .as_str()
    {
        "image/png" => Some("image/png"),
        "image/jpeg" | "image/jpg" => Some("image/jpeg"),
        _ => None,
    }
}

fn stub_signature(key: &str) -> String {
    let mut state: u32 = 0x811c_9dc5;
    for ch in key.encode_utf16() {
        state = (state ^ ch as u32).wrapping_mul(0x0100_0193);
    }
    if state == 0 {
        state = 0x811c_9dc5;
    }
    let mut bytes = Vec::with_capacity(256);
    for _ in 0..256 {
        state ^= state << 13;
        state ^= state >> 17;
        state ^= state << 5;
        bytes.push((state & 0xff) as u8);
    }
    STANDARD.encode(bytes)
}

async fn serve_image(
    state: &AppState,
    headers: &HeaderMap,
    key: &str,
    sig: Option<&str>,
) -> Result<Response, ApiError> {
    if key.is_empty() || key.contains("..") || key.starts_with('/') {
        return Err(ApiError::bad_request("invalid image key"));
    }

    // Bundled static images win over stored objects.
    let static_hit = static_file(key);
    let (bytes, content_type) = if let Some((ct, data)) = static_hit {
        (data, ct)
    } else {
        // Extension keys live in the image namespace; extensionless names are `storage`
        // uploads served from the shared CDN bucket under `image/`.
        let filename = key.rsplit('/').next().unwrap_or(key);
        let lookup_keys: Vec<String> = if filename.contains('.') {
            vec![key.to_string(), format!("image/{key}")]
        } else {
            vec![format!("image/{key}"), key.to_string()]
        };
        let mut found = None;
        for candidate in lookup_keys {
            if let Some((data, ct)) = read_file(state, &candidate).await? {
                if let Some(served) = stored_content_type(&ct) {
                    found = Some((data, served));
                    break;
                }
            }
        }
        match found {
            Some(hit) => hit,
            None => (FALLBACK.to_vec(), "image/png"),
        }
    };

    let mut response = serve_bytes(&bytes, content_type, headers, false, IMG_CACHE_CONTROL)?;
    if sig == Some("p1") {
        let value = format!("key-id=KEY:RSA:p1.rec.net; data={}", stub_signature(key));
        if let Ok(header_value) = HeaderValue::from_str(&value) {
            response
                .headers_mut()
                .insert("content-signature", header_value);
        }
    }
    Ok(response)
}

async fn image_by_key(
    State(state): State<AppState>,
    headers: HeaderMap,
    uri: axum::http::Uri,
    Path(key): Path<String>,
) -> Result<Response, ApiError> {
    let sig = query_get(uri.query(), "sig");
    serve_image(&state, &headers, &key, sig.as_deref()).await
}

async fn openapi() -> ApiResult {
    ok(json!({
        "openapi": "3.1.0",
        "info": { "title": "recflare img (Rust)", "version": env!("CARGO_PKG_VERSION") },
        "paths": {}
    }))
}

pub fn router() -> Router<AppState> {
    Router::new()
        .route("/", get(health))
        .route("/openapi.json", get(openapi))
        .route("/{*key}", get(image_by_key))
}

// Keep the default key referenced in one place for readers of this module.
#[allow(dead_code)]
const _DEFAULT_KEY: &str = DEFAULT_KEY;

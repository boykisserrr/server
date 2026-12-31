use std::collections::HashSet;

use axum::{
    Router,
    extract::Path,
    http::{HeaderMap, StatusCode, header},
    response::{IntoResponse, Response},
    routing::get,
};
use serde_json::{Value, json};
use sha2::{Digest, Sha256};

use crate::{
    error::ApiResult,
    state::AppState,
    util::{ok, percent_decode, query_pairs},
};

fn static_file(name: &str) -> Option<&'static str> {
    Some(match name {
        "WatchHome" => include_str!("../../assets/community/discovery/WatchHome.json"),
        "PlayHighlight" => include_str!("../../assets/community/discovery/PlayHighlight.json"),
        "CommunityBoard" => include_str!("../../assets/community/discovery/CommunityBoard.json"),
        "PlayMenuTabs" => include_str!("../../assets/community/discovery/PlayMenuTabs.json"),
        "PlayCategories" => include_str!("../../assets/community/discovery/PlayCategories.json"),
        "StoreCategories" => include_str!("../../assets/community/discovery/StoreCategories.json"),
        "StoreFeatured" => include_str!("../../assets/community/discovery/StoreFeatured.json"),
        "StoreClothing" => include_str!("../../assets/community/discovery/StoreClothing.json"),
        "StoreAppearance" => include_str!("../../assets/community/discovery/StoreAppearance.json"),
        "StoreAccessories" => {
            include_str!("../../assets/community/discovery/StoreAccessories.json")
        }
        "StoreStyling" => include_str!("../../assets/community/discovery/StoreStyling.json"),
        "StoreSkins" => include_str!("../../assets/community/discovery/StoreSkins.json"),
        "StoreConsumables" => {
            include_str!("../../assets/community/discovery/StoreConsumables.json")
        }
        "sections" => include_str!("../../assets/community/discovery/sections.json"),
        _ => return None,
    })
}

fn etag_for(body: &str) -> String {
    let digest = Sha256::digest(body.as_bytes());
    format!(
        "\"{}\"",
        digest
            .iter()
            .map(|b| format!("{b:02x}"))
            .collect::<String>()
    )
}

fn json_with_etag(headers: &HeaderMap, body: &'static str) -> Response {
    let etag = etag_for(body);
    let matches = headers
        .get(header::IF_NONE_MATCH)
        .and_then(|v| v.to_str().ok())
        .map(|v| v.trim() == etag || v.trim() == "*")
        .unwrap_or(false);
    if matches {
        return (StatusCode::NOT_MODIFIED, [(header::ETAG, etag)]).into_response();
    }
    (
        StatusCode::OK,
        [
            (header::CONTENT_TYPE, "application/json".to_string()),
            (header::ETAG, etag),
            (header::CACHE_CONTROL, "no-cache".to_string()),
        ],
        body,
    )
        .into_response()
}

async fn health() -> axum::Json<Value> {
    axum::Json(json!({ "service": "discovery", "status": "ok" }))
}

fn rows(value: &str) -> Vec<Value> {
    serde_json::from_str::<Vec<Value>>(value).unwrap_or_default()
}

async fn bulk(uri: axum::http::Uri, headers: HeaderMap) -> Response {
    let wanted: Vec<String> = query_pairs(uri.query())
        .into_iter()
        .filter(|(k, _)| k.eq_ignore_ascii_case("id"))
        .map(|(_, v)| v)
        .collect();
    if wanted.is_empty() {
        return ok(json!([])).unwrap_or_else(|e| e.into_response());
    }
    let wanted: HashSet<String> = wanted.into_iter().collect();
    let mut catalogue = rows(static_file("sections").unwrap_or("[]"));
    let existing: HashSet<String> = catalogue
        .iter()
        .filter_map(|s| s.get("id").and_then(Value::as_str).map(str::to_string))
        .collect();
    for row in rows(static_file("PlayHighlight").unwrap_or("[]")) {
        let id = row
            .get("id")
            .and_then(Value::as_str)
            .unwrap_or("")
            .to_string();
        let source_ok = row.get("source").and_then(Value::as_str) == Some("CarouselEndpoint");
        let meta = row
            .get("sourceMetadata")
            .and_then(Value::as_str)
            .unwrap_or("");
        let curated = !meta.is_empty() && meta.contains('.');
        if source_ok && curated && !existing.contains(&id) {
            catalogue.push(row);
        }
    }
    catalogue.retain(|row| {
        row.get("id")
            .and_then(Value::as_str)
            .map(|id| wanted.contains(id))
            .unwrap_or(false)
    });
    let body = serde_json::to_string(&catalogue).unwrap_or_else(|_| "[]".into());
    // Reply through a leaked string because the response helper takes 'static. The payload is
    // small and generated per request; using a direct response keeps it simple and safe.
    let etag = etag_for(&body);
    let matches = headers
        .get(header::IF_NONE_MATCH)
        .and_then(|v| v.to_str().ok())
        .map(|v| v.trim() == etag)
        .unwrap_or(false);
    if matches {
        return (StatusCode::NOT_MODIFIED, [(header::ETAG, etag)]).into_response();
    }
    (
        StatusCode::OK,
        [
            (header::CONTENT_TYPE, "application/json".to_string()),
            (header::ETAG, etag),
            (header::CACHE_CONTROL, "no-cache".to_string()),
        ],
        body,
    )
        .into_response()
}

async fn page_source(Path(kind): Path<String>, headers: HeaderMap) -> Response {
    let decoded = percent_decode(&kind);
    // Exact, case-sensitive file names only. Anything with a dot or slash is not a page.
    if decoded.contains("..")
        || decoded.contains('/')
        || decoded.contains('\\')
        || decoded.ends_with(".json")
    {
        return StatusCode::NOT_FOUND.into_response();
    }
    match static_file(&decoded) {
        Some(body) if decoded != "sections" => json_with_etag(&headers, body),
        _ => StatusCode::NOT_FOUND.into_response(),
    }
}

async fn openapi() -> ApiResult {
    ok(json!({
        "openapi": "3.1.0",
        "info": { "title": "recflare discovery (Rust)", "version": env!("CARGO_PKG_VERSION") },
        "paths": {}
    }))
}

pub fn router() -> Router<AppState> {
    Router::new()
        .route("/", get(health))
        .route("/sections/bulk", get(bulk))
        .route("/sections/pagesource/{type}", get(page_source))
        .route("/openapi.json", get(openapi))
}

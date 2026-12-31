use axum::{
    Router,
    body::Bytes,
    http::{Method, StatusCode},
    response::IntoResponse,
    routing::get,
};
use serde_json::{Value, json};

use crate::{error::ApiResult, state::AppState, util::ok};

const CATALOG: &str = include_str!("../../assets/community/catalog-v1-all.json");
const PLACEHOLDER_TRANSACTION_ID: i64 = 1_234_567_890;

async fn health() -> axum::Json<Value> {
    axum::Json(json!({ "service": "commerce", "status": "ok" }))
}

async fn catalog() -> ApiResult {
    let value: Value = serde_json::from_str(CATALOG).unwrap_or_else(|_| json!([]));
    ok(value)
}

async fn has_spent_money() -> ApiResult {
    ok(false)
}

async fn is_restricted() -> ApiResult {
    ok(false)
}

async fn initiate_purchase() -> ApiResult {
    ok(json!({ "transactionId": PLACEHOLDER_TRANSACTION_ID }))
}

async fn clean_up_pending() -> ApiResult {
    ok(json!([]))
}

async fn campaigns() -> ApiResult {
    ok(json!([]))
}

async fn reminders() -> ApiResult {
    ok(json!([]))
}

async fn fallback(method: Method) -> axum::response::Response {
    if method == Method::OPTIONS {
        return StatusCode::NO_CONTENT.into_response();
    }
    ok(json!([])).unwrap_or_else(|e| e.into_response())
}

async fn openapi() -> ApiResult {
    ok(json!({
        "openapi": "3.1.0",
        "info": { "title": "recflare commerce (Rust)", "version": env!("CARGO_PKG_VERSION") },
        "paths": {}
    }))
}

pub fn router() -> Router<AppState> {
    Router::new()
        .route("/", get(health))
        .route("/api/catalog/v1/all", get(catalog))
        .route("/purchase/v1/hasspentmoney", get(has_spent_money))
        .route(
            "/purchaseRestriction/isplayerrestricted",
            get(is_restricted),
        )
        .route(
            "/purchase/v1/initiatepurchase",
            axum::routing::post(initiate_purchase),
        )
        .route(
            "/purchase/v1/cleanuppending",
            get(clean_up_pending).post(clean_up_pending),
        )
        .route("/purchasecampaign/allcurrent/v2", get(campaigns))
        .route("/reminder/currentTokenBundles/v2", get(reminders))
        .route("/openapi.json", get(openapi))
        .fallback(fallback)
}

#[allow(dead_code)]
fn _touch(_: Bytes) {}

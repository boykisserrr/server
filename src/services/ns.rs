use axum::{Json, Router, extract::State, routing::get};
use serde_json::{Value, json};

use crate::{error::ApiError, state::AppState};

/// The service labels the game client asks for, and the default subdomain of each.
const SERVICE_SUBDOMAINS: &[(&str, &str)] = &[
    ("Accounts", "accounts"),
    ("AI", "ai"),
    ("API", "api"),
    ("Auth", "auth"),
    ("BugReporting", "bugreporting"),
    ("Cards", "cards"),
    ("CDN", "cdn"),
    ("Chat", "chat"),
    ("Clubs", "clubs"),
    ("CMS", "cms"),
    ("Commerce", "commerce"),
    ("Data", "data"),
    ("DataCollection", "datacollection"),
    ("Discovery", "discovery"),
    ("Econ", "econ"),
    ("GameLogs", "gamelogs"),
    ("Geo", "geo"),
    ("Images", "img"),
    ("Leaderboard", "leaderboard"),
    ("Link", "link"),
    ("Lists", "lists"),
    ("Matchmaking", "match"),
    ("Moderation", "moderation"),
    ("Notifications", "notify"),
    ("PlatformNotifications", "platformnotifications"),
    ("PlayerSettings", "playersettings"),
    ("RoomComments", "roomcomments"),
    ("RoomieIntegrations", "roomieintegrations"),
    ("Rooms", "rooms"),
    ("Storage", "storage"),
    ("Strings", "strings"),
    ("StringsCDN", "strings-cdn"),
    ("Studio", "studio"),
    ("Thorn", "thorn"),
    ("Videos", "videos"),
    ("WWW", "www"),
];

/// Build the discovery document. In this local rewrite every service lives under the
/// public base URL as a path prefix (`{base}/{sub}`), so the document works on
/// `127.0.0.1`, a LAN address, or a public hostname without DNS wildcards.
pub fn build_endpoints(state: &AppState) -> Value {
    let mut map = serde_json::Map::new();
    for (label, sub) in SERVICE_SUBDOMAINS {
        map.insert(
            (*label).to_string(),
            json!(format!("{}/{}", state.config.public_url, sub)),
        );
    }
    Value::Object(map)
}

async fn root(State(state): State<AppState>) -> Result<Json<Value>, ApiError> {
    Ok(Json(build_endpoints(&state)))
}

async fn not_found() -> Result<Json<Value>, ApiError> {
    Err(ApiError::not_found("not_found"))
}

pub fn router() -> Router<AppState> {
    Router::new().route("/", get(root)).fallback(not_found)
}

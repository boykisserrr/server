//! The catch-all Game API service.
//!
//! This is the Rust port of the upstream `api` worker. The core surfaces the game client
//! calls while loading and playing are implemented against the local SQLite database:
//! config, relationships, direct messages, player events, reputation, saved-image
//! metadata, photo-tagging settings, and the small static gameplay endpoints. Routes that
//! are not ported yet fall through to a structured empty default instead of a 404.

use std::{
    collections::{HashMap, HashSet},
    sync::LazyLock,
};

use axum::{
    Json, Router,
    body::Bytes,
    extract::{FromRequest, Multipart, Path, Request, State},
    http::{HeaderMap, Method, StatusCode, Uri, header},
    response::{IntoResponse, Response},
    routing::{get, post, put},
};
use base64::{Engine as _, engine::general_purpose::STANDARD as BASE64_STANDARD};
use chrono::{DateTime, Datelike, Duration, SecondsFormat, Utc};
use rusqlite::{Connection, OptionalExtension, params};
use serde_json::{Map, Value, json};
use sha2::{Digest, Sha256};

use crate::{
    auth::{load_account, optional_claims},
    error::{ApiError, ApiResult},
    state::AppState,
    util::{form_all, now_iso, now_secs, ok, parse_form_like, query_get, query_pairs},
};

// ---------------------------------------------------------------------------
// Static assets (copied from the upstream api static directory)
// ---------------------------------------------------------------------------

static API_CONFIG_V2: LazyLock<Value> = LazyLock::new(|| {
    serde_json::from_str(include_str!("../../assets/api/api-config-v2.json")).unwrap_or(Value::Null)
});
static GAMECONFIGS_2023: LazyLock<Value> = LazyLock::new(|| {
    serde_json::from_str(include_str!("../../assets/api/gameconfigs-v1-all.json"))
        .unwrap_or(Value::Null)
});
static GAMECONFIGS_2025: LazyLock<Value> = LazyLock::new(|| {
    serde_json::from_str(include_str!(
        "../../assets/api/gameconfigs-v1-all-2025.json"
    ))
    .unwrap_or(Value::Null)
});
static CHARADES: LazyLock<Value> = LazyLock::new(|| {
    serde_json::from_str(include_str!("../../assets/api/charades.json")).unwrap_or(Value::Null)
});
static CHARADES_APRIL: LazyLock<Value> = LazyLock::new(|| {
    serde_json::from_str(include_str!("../../assets/api/charades-april.json"))
        .unwrap_or(Value::Null)
});
static COMMUNITY_BOARD: LazyLock<Value> = LazyLock::new(|| {
    serde_json::from_str(include_str!("../../assets/api/community-board.json"))
        .unwrap_or(Value::Null)
});

const SUPPORTED_BUILDS: &[&str] = &[
    "20230414", "20250718", "20260323", "20250424", "20231207", "20230616",
];
const GAME_VERSION: &str = "20230414";
const MAX_EVENT_NAME_LENGTH: usize = 64;
const MAX_EVENT_DESCRIPTION_LENGTH: usize = 512;
const EVENT_IMAGE_FALLBACK: &str = "Placeholder.png";

fn progression_event_file(id: i64) -> Option<&'static str> {
    Some(match id {
        13 => include_str!("../../assets/api/progression-events/Anime_Season_EventId_13.json"),
        8 => include_str!("../../assets/api/progression-events/Base_Event_EventId_8.json"),
        2 => include_str!(
            "../../assets/api/progression-events/Coming_in_Hot_Progression_Event_Alpha_EventId_2.json"
        ),
        9 => include_str!("../../assets/api/progression-events/Invasion_2_EventId_9.json"),
        6 => include_str!("../../assets/api/progression-events/Invasion_EventId_6.json"),
        15 => include_str!("../../assets/api/progression-events/Medieval_Season_EventId_15.json"),
        5 => include_str!(
            "../../assets/api/progression-events/Progression_Event_Alpha_Repeat_EventId_5.json"
        ),
        3 => include_str!("../../assets/api/progression-events/Rec_Room_EventId_3.json"),
        12 => include_str!(
            "../../assets/api/progression-events/Science_Experiment_Restoration_EventId_12.json"
        ),
        7 => include_str!("../../assets/api/progression-events/Science_Party_EventId_7.json"),
        14 => include_str!("../../assets/api/progression-events/Summer_Party_EventId_14.json"),
        16 => include_str!(
            "../../assets/api/progression-events/Treat_Collection_Challenge_EventId_16.json"
        ),
        17 => include_str!("../../assets/api/progression-events/Tricks_Challenge_EventId_17.json"),
        18 => include_str!("../../assets/api/progression-events/Yetis_Challenge_EventId_18.json"),
        _ => return None,
    })
}

// ---------------------------------------------------------------------------
// Small shared helpers
// ---------------------------------------------------------------------------

fn ensure_schema(conn: &Connection) -> rusqlite::Result<()> {
    conn.execute_batch(
        r#"
        CREATE TABLE IF NOT EXISTS api_rel (
            id INTEGER PRIMARY KEY AUTOINCREMENT,
            requester_id INTEGER NOT NULL,
            target_id INTEGER NOT NULL,
            relationship_type INTEGER NOT NULL DEFAULT 0,
            requester_favorited INTEGER NOT NULL DEFAULT 0,
            requester_ignored INTEGER NOT NULL DEFAULT 0,
            requester_muted INTEGER NOT NULL DEFAULT 0,
            target_favorited INTEGER NOT NULL DEFAULT 0,
            target_ignored INTEGER NOT NULL DEFAULT 0,
            target_muted INTEGER NOT NULL DEFAULT 0,
            requester_voice_volume INTEGER NOT NULL DEFAULT 100,
            target_voice_volume INTEGER NOT NULL DEFAULT 100
        );
        CREATE UNIQUE INDEX IF NOT EXISTS api_rel_pair ON api_rel (requester_id, target_id);

        CREATE TABLE IF NOT EXISTS api_notif (
            notification_id INTEGER PRIMARY KEY AUTOINCREMENT,
            from_player_id INTEGER NOT NULL,
            to_player_id INTEGER NOT NULL,
            type INTEGER NOT NULL,
            data TEXT,
            room_id INTEGER,
            player_event_id INTEGER,
            sent_time TEXT NOT NULL
        );
        CREATE INDEX IF NOT EXISTS api_notif_recipient ON api_notif (to_player_id, notification_id DESC);
        CREATE INDEX IF NOT EXISTS api_notif_sender ON api_notif (from_player_id, sent_time);

        CREATE TABLE IF NOT EXISTS api_rep (
            account_id INTEGER PRIMARY KEY,
            data TEXT NOT NULL
        );
        CREATE TABLE IF NOT EXISTS inventions (
            invention_id INTEGER PRIMARY KEY,
            creator_id INTEGER NOT NULL,
            data TEXT NOT NULL
        );
        CREATE TABLE IF NOT EXISTS api_reports (
            report_id INTEGER PRIMARY KEY AUTOINCREMENT,
            data TEXT NOT NULL,
            created_at TEXT NOT NULL
        );
        CREATE TABLE IF NOT EXISTS api_image_cheers (
            image_id INTEGER NOT NULL,
            account_id INTEGER NOT NULL,
            PRIMARY KEY (image_id, account_id)
        );
        CREATE TABLE IF NOT EXISTS api_event_seq (id INTEGER PRIMARY KEY AUTOINCREMENT);
        CREATE TABLE IF NOT EXISTS api_event_tags (
            event_id INTEGER NOT NULL,
            tag TEXT NOT NULL,
            type INTEGER NOT NULL DEFAULT 0,
            ord INTEGER NOT NULL DEFAULT 0,
            PRIMARY KEY (event_id, tag)
        );
        CREATE TABLE IF NOT EXISTS api_event_broadcast (
            event_id INTEGER PRIMARY KEY,
            room_instance_id INTEGER NOT NULL
        );
        CREATE TABLE IF NOT EXISTS api_progression (
            account_id INTEGER PRIMARY KEY,
            level INTEGER NOT NULL DEFAULT 1,
            xp INTEGER NOT NULL DEFAULT 0
        );
        CREATE TABLE IF NOT EXISTS outfit (
            account_id INTEGER NOT NULL,
            set_id INTEGER NOT NULL,
            avatar TEXT NOT NULL,
            PRIMARY KEY (account_id, set_id)
        );
        "#,
    )
}

async fn schema(state: &AppState) -> Result<tokio::sync::MutexGuard<'_, Connection>, ApiError> {
    let conn = state.db.lock().await;
    ensure_schema(&conn)?;
    Ok(conn)
}

async fn authed_id(state: &AppState, headers: &HeaderMap) -> Result<i64, ApiError> {
    let claims = crate::auth::require_claims(state, headers)?;
    claims.account_id().ok_or_else(ApiError::unauthorized)
}

fn internal_unauthorized() -> Response {
    StatusCode::UNAUTHORIZED.into_response()
}

fn err_envelope(status: StatusCode, error: &str) -> Response {
    (status, Json(json!({ "success": false, "error": error }))).into_response()
}

fn parse_body_fields(headers: &HeaderMap, body: &[u8]) -> Result<Vec<(String, String)>, ApiError> {
    parse_form_like(
        headers
            .get(header::CONTENT_TYPE)
            .and_then(|v| v.to_str().ok()),
        body,
    )
}

fn body_json(body: &[u8]) -> Value {
    serde_json::from_slice(body).unwrap_or(Value::Null)
}

fn field<'a>(fields: &'a [(String, String)], names: &[&str]) -> Option<&'a str> {
    for name in names {
        if let Some((_, v)) = fields.iter().find(|(k, _)| k.eq_ignore_ascii_case(name)) {
            return Some(v.as_str());
        }
    }
    None
}

fn query_all(uri: &Uri, keys: &[&str]) -> Vec<String> {
    query_pairs(uri.query())
        .into_iter()
        .filter(|(k, _)| keys.iter().any(|want| k.eq_ignore_ascii_case(want)))
        .map(|(_, v)| v)
        .collect()
}

fn parse_ids(raw: &[String]) -> Vec<i64> {
    raw.iter()
        .flat_map(|v| v.split(','))
        .filter_map(|s| s.trim().parse::<i64>().ok())
        .collect()
}

fn normalized_build(version: &str) -> String {
    version
        .split('.')
        .next()
        .filter(|b| b.len() == 8 && b.chars().all(|c| c.is_ascii_digit()))
        .unwrap_or(GAME_VERSION)
        .to_string()
}

fn caller_build(state: &AppState, headers: &HeaderMap) -> String {
    optional_claims(state, headers)
        .map(|c| c.build())
        .unwrap_or_else(|| GAME_VERSION.to_string())
}

fn json_i64(obj: &Map<String, Value>, keys: &[&str]) -> Option<i64> {
    for k in keys {
        match obj.get(*k) {
            Some(Value::Number(n)) => {
                if let Some(i) = n.as_i64() {
                    return Some(i);
                }
                if let Some(f) = n.as_f64() {
                    return Some(f as i64);
                }
            }
            Some(Value::String(s)) => {
                if let Ok(i) = s.trim().parse::<i64>() {
                    return Some(i);
                }
                if let Ok(f) = s.trim().parse::<f64>() {
                    return Some(f as i64);
                }
            }
            Some(Value::Bool(b)) => return Some(if *b { 1 } else { 0 }),
            _ => {}
        }
    }
    None
}

fn json_str<'a>(obj: &'a Map<String, Value>, keys: &[&str]) -> Option<&'a str> {
    for k in keys {
        if let Some(Value::String(s)) = obj.get(*k) {
            return Some(s.as_str());
        }
    }
    None
}

fn json_bool(obj: &Map<String, Value>, keys: &[&str]) -> Option<bool> {
    for k in keys {
        match obj.get(*k) {
            Some(Value::Bool(b)) => return Some(*b),
            Some(Value::String(s)) => match s.trim().to_ascii_lowercase().as_str() {
                "true" | "1" => return Some(true),
                "false" | "0" => return Some(false),
                _ => {}
            },
            Some(Value::Number(n)) => return n.as_i64().map(|v| v != 0),
            _ => {}
        }
    }
    None
}

/// Parse a body into a flat map, supporting JSON objects and form fields.
fn parse_any_object(headers: &HeaderMap, body: &[u8]) -> Map<String, Value> {
    let ct = headers
        .get(header::CONTENT_TYPE)
        .and_then(|v| v.to_str().ok())
        .unwrap_or("");
    if ct.to_ascii_lowercase().contains("json") {
        return body_json(body).as_object().cloned().unwrap_or_default();
    }
    let mut map = Map::new();
    for (k, v) in query_pairs(Some(&String::from_utf8_lossy(body))) {
        map.insert(k, Value::String(v));
    }
    map
}

// ---------------------------------------------------------------------------
// Config routes
// ---------------------------------------------------------------------------

async fn config_v2(State(state): State<AppState>) -> ApiResult {
    let mut value = API_CONFIG_V2.clone();
    if let Some(obj) = value.as_object_mut() {
        obj.insert(
            "ShareBaseUrl".into(),
            json!(format!("{}/www/{{0}}", state.config.public_url)),
        );
    }
    ok(value)
}

async fn config_amplitude() -> ApiResult {
    ok(json!({
        "AmplitudeKey": "",
        "UseRudderStack": false,
        "RudderStackKey": "",
        "UseStatSig": false,
        "StatSigKey": "",
        "StatSigEnvironment": 0,
    }))
}

async fn config_azurespeech() -> ApiResult {
    ok(json!({
        "Key": "dce8de5b297747d9b5bddcc7f19e8c5b",
        "Region": "eastus",
        "Enabled": false,
    }))
}

async fn config_backtrace() -> ApiResult {
    ok(json!({
        "ReportBudget": 0,
        "FilterType": 0,
        "SampleRate": 0,
        "LogLineCount": 0,
        "CaptureNativeCrashes": 0,
        "ANRThresholdMs": 0,
        "MessageCount": 0,
        "MessageRegex": "",
        "VersionRegex": "",
    }))
}

async fn versioncheck(uri: Uri) -> ApiResult {
    let v = query_get(uri.query(), "v").unwrap_or_default();
    let build = normalized_build(&v);
    let supported = SUPPORTED_BUILDS.contains(&build.as_str());
    ok(json!({
        "VersionStatus": if supported { 0 } else { 1 },
        "UpdateNotificationStage": 0,
        "IsVersionIslanded": false,
        "IsCrossPlayDisabled": false,
    }))
}

async fn versioncheck_islanded() -> ApiResult {
    ok(json!([]))
}

async fn gameconfigs(State(state): State<AppState>, headers: HeaderMap) -> ApiResult {
    let build = caller_build(&state, &headers);
    let value = if build.as_str() > GAME_VERSION {
        GAMECONFIGS_2025.clone()
    } else {
        GAMECONFIGS_2023.clone()
    };
    ok(value)
}

async fn statsig_user_properties() -> ApiResult {
    ok(json!({ "success": true }))
}

async fn voice_config() -> ApiResult {
    ok(json!({}))
}

// ---------------------------------------------------------------------------
// Relationships
// ---------------------------------------------------------------------------

const REL_NONE: i64 = 0;
const REL_SENT: i64 = 1;
const REL_RECEIVED: i64 = 2;
const REL_FRIEND: i64 = 3;

#[derive(Debug, Clone)]
struct RelRow {
    id: i64,
    requester_id: i64,
    target_id: i64,
    relationship_type: i64,
    requester_favorited: i64,
    requester_ignored: i64,
    requester_muted: i64,
    target_favorited: i64,
    target_ignored: i64,
    target_muted: i64,
    requester_voice_volume: i64,
    target_voice_volume: i64,
}

fn rel_from_row(row: &rusqlite::Row<'_>) -> rusqlite::Result<RelRow> {
    Ok(RelRow {
        id: row.get(0)?,
        requester_id: row.get(1)?,
        target_id: row.get(2)?,
        relationship_type: row.get(3)?,
        requester_favorited: row.get(4)?,
        requester_ignored: row.get(5)?,
        requester_muted: row.get(6)?,
        target_favorited: row.get(7)?,
        target_ignored: row.get(8)?,
        target_muted: row.get(9)?,
        requester_voice_volume: row.get(10)?,
        target_voice_volume: row.get(11)?,
    })
}

const REL_COLS: &str = "id, requester_id, target_id, relationship_type, requester_favorited, requester_ignored, requester_muted, target_favorited, target_ignored, target_muted, requester_voice_volume, target_voice_volume";

fn find_rel(conn: &Connection, a: i64, b: i64) -> rusqlite::Result<Option<RelRow>> {
    conn.query_row(
        &format!(
            "SELECT {REL_COLS} FROM api_rel WHERE (requester_id = ?1 AND target_id = ?2) OR (requester_id = ?2 AND target_id = ?1) LIMIT 1"
        ),
        params![a, b],
        rel_from_row,
    )
    .optional()
}

fn flip_type(t: i64) -> i64 {
    match t {
        REL_SENT => REL_RECEIVED,
        REL_RECEIVED => REL_SENT,
        other => other,
    }
}

fn rel_self_type(row: &RelRow, player: i64) -> i64 {
    if row.requester_id == player {
        row.relationship_type
    } else {
        flip_type(row.relationship_type)
    }
}

fn rel_json(row: &RelRow, player: i64) -> Value {
    let is_req = row.requester_id == player;
    json!({
        "PlayerID": if is_req { row.target_id } else { row.requester_id },
        "RelationshipType": if is_req { row.relationship_type } else { flip_type(row.relationship_type) },
        "Favorited": if is_req { row.requester_favorited } else { row.target_favorited },
        "Ignored": if is_req { row.requester_ignored } else { row.target_ignored },
        "Muted": if is_req { row.requester_muted } else { row.target_muted },
        "VoiceVolume": if is_req { row.requester_voice_volume } else { row.target_voice_volume },
    })
}

fn none_rel(other_id: i64) -> Value {
    json!({
        "PlayerID": other_id,
        "RelationshipType": 0,
        "Favorited": 0,
        "Ignored": 0,
        "Muted": 0,
        "VoiceVolume": 100,
    })
}

fn set_rel_type(conn: &Connection, id: i64, t: i64) -> rusqlite::Result<()> {
    conn.execute(
        "UPDATE api_rel SET relationship_type = ?2 WHERE id = ?1",
        params![id, t],
    )?;
    Ok(())
}

/// Turn a stored pair so the given player is the requester, preserving each player's flags.
fn make_requester(conn: &Connection, row: &RelRow, requester: i64) -> rusqlite::Result<()> {
    if row.requester_id == requester {
        return Ok(());
    }
    conn.execute(
        "UPDATE api_rel SET
            requester_id = ?2, target_id = ?3,
            requester_favorited = target_favorited, target_favorited = requester_favorited,
            requester_ignored = target_ignored, target_ignored = requester_ignored,
            requester_muted = target_muted, target_muted = requester_muted,
            requester_voice_volume = target_voice_volume, target_voice_volume = requester_voice_volume
         WHERE id = ?1",
        params![row.id, requester, row.requester_id],
    )?;
    Ok(())
}

fn rel_change(
    conn: &Connection,
    player: i64,
    other: i64,
) -> rusqlite::Result<(Value, Value, Option<RelRow>)> {
    match find_rel(conn, player, other)? {
        Some(row) => Ok((rel_json(&row, player), rel_json(&row, other), Some(row))),
        None => Ok((none_rel(other), none_rel(player), None)),
    }
}

fn send_friend_request(
    conn: &Connection,
    player: i64,
    other: i64,
) -> rusqlite::Result<(Value, Value)> {
    match find_rel(conn, player, other)? {
        None => {
            conn.execute(
                "INSERT INTO api_rel (requester_id, target_id, relationship_type) VALUES (?1, ?2, ?3)",
                params![player, other, REL_SENT],
            )?;
        }
        Some(row) => {
            let self_type = rel_self_type(&row, player);
            match self_type {
                REL_FRIEND | REL_SENT => {}
                REL_RECEIVED => set_rel_type(conn, row.id, REL_FRIEND)?,
                _ => {
                    make_requester(conn, &row, player)?;
                    set_rel_type(conn, row.id, REL_SENT)?;
                }
            }
        }
    }
    let (a, b, _) = rel_change(conn, player, other)?;
    Ok((a, b))
}

fn accept_friend_request(
    conn: &Connection,
    player: i64,
    other: i64,
) -> rusqlite::Result<(Value, Value)> {
    if let Some(row) = find_rel(conn, player, other)? {
        if rel_self_type(&row, player) == REL_RECEIVED {
            set_rel_type(conn, row.id, REL_FRIEND)?;
        }
    }
    let (a, b, _) = rel_change(conn, player, other)?;
    Ok((a, b))
}

fn remove_friend(conn: &Connection, player: i64, other: i64) -> rusqlite::Result<(Value, Value)> {
    if let Some(row) = find_rel(conn, player, other)? {
        if row.relationship_type != REL_NONE {
            set_rel_type(conn, row.id, REL_NONE)?;
        }
    }
    let (a, b, _) = rel_change(conn, player, other)?;
    Ok((a, b))
}

fn add_friend(conn: &Connection, player: i64, other: i64) -> rusqlite::Result<(Value, Value)> {
    match find_rel(conn, player, other)? {
        None => {
            conn.execute(
                "INSERT INTO api_rel (requester_id, target_id, relationship_type) VALUES (?1, ?2, ?3)",
                params![player, other, REL_FRIEND],
            )?;
        }
        Some(row) => {
            if rel_self_type(&row, player) != REL_FRIEND {
                set_rel_type(conn, row.id, REL_FRIEND)?;
            }
        }
    }
    let (a, b, _) = rel_change(conn, player, other)?;
    Ok((a, b))
}

fn set_rel_flag(
    conn: &Connection,
    player: i64,
    other: i64,
    flag: &str,
    value: bool,
) -> rusqlite::Result<Value> {
    let v = if value { 1 } else { 0 };
    let row = match find_rel(conn, player, other)? {
        Some(row) => row,
        None => {
            conn.execute(
                "INSERT INTO api_rel (requester_id, target_id, relationship_type) VALUES (?1, ?2, 0)",
                params![player, other],
            )?;
            find_rel(conn, player, other)?.expect("inserted row")
        }
    };
    let side = if row.requester_id == player {
        "requester"
    } else {
        "target"
    };
    let col = match flag {
        "favorited" => "favorited",
        "ignored" => "ignored",
        "muted" => "muted",
        _ => return Ok(rel_json(&row, player)),
    };
    conn.execute(
        &format!("UPDATE api_rel SET {side}_{col} = ?2 WHERE id = ?1"),
        params![row.id, v],
    )?;
    let updated = find_rel(conn, player, other)?.unwrap_or(row);
    Ok(rel_json(&updated, player))
}

fn set_voice_volume(
    conn: &Connection,
    player: i64,
    other: i64,
    volume: i64,
) -> rusqlite::Result<Value> {
    let row = match find_rel(conn, player, other)? {
        Some(row) => row,
        None => {
            conn.execute(
                "INSERT INTO api_rel (requester_id, target_id, relationship_type, requester_voice_volume) VALUES (?1, ?2, 0, ?3)",
                params![player, other, volume],
            )?;
            find_rel(conn, player, other)?.expect("inserted row")
        }
    };
    let side = if row.requester_id == player {
        "requester"
    } else {
        "target"
    };
    conn.execute(
        &format!("UPDATE api_rel SET {side}_voice_volume = ?2 WHERE id = ?1"),
        params![row.id, volume],
    )?;
    let updated = find_rel(conn, player, other)?.unwrap_or(row);
    Ok(rel_json(&updated, player))
}

async fn relationships_get(State(state): State<AppState>, headers: HeaderMap) -> ApiResult {
    let id = authed_id(&state, &headers).await?;
    let conn = schema(&state).await?;
    let mut stmt = conn.prepare(&format!(
        "SELECT {REL_COLS} FROM api_rel WHERE requester_id = ?1 OR target_id = ?1 ORDER BY id ASC"
    ))?;
    let rows = stmt.query_map(params![id], rel_from_row)?;
    let mut out = Vec::new();
    for row in rows {
        out.push(rel_json(&row?, id));
    }
    ok(out)
}

async fn relationships_mutual(
    State(state): State<AppState>,
    headers: HeaderMap,
    uri: Uri,
) -> ApiResult {
    let id = authed_id(&state, &headers).await?;
    let other = query_get(uri.query(), "id")
        .and_then(|s| s.parse::<i64>().ok())
        .unwrap_or(0);
    if other <= 0 || other == id {
        return ok(json!([]));
    }
    let mutual: Vec<i64> = {
        let conn = schema(&state).await?;
        let friend_ids = |player: i64| -> rusqlite::Result<HashSet<i64>> {
            let mut stmt = conn.prepare(
                "SELECT CASE WHEN requester_id = ?1 THEN target_id ELSE requester_id END
                 FROM api_rel WHERE relationship_type = 3 AND (requester_id = ?1 OR target_id = ?1)",
            )?;
            let rows = stmt.query_map(params![player], |row| row.get::<_, i64>(0))?;
            let mut set = HashSet::new();
            for r in rows {
                set.insert(r?);
            }
            Ok(set)
        };
        let mine = friend_ids(id)?;
        let theirs = friend_ids(other)?;
        let mut out: Vec<i64> = mine.intersection(&theirs).copied().collect();
        out.sort_unstable();
        out.truncate(100);
        out
    };
    let mut cards = Vec::new();
    for other_id in mutual {
        if let Some(account) = load_account(&state, other_id).await? {
            cards.push(json!({
                "AccountId": account.account_id,
                "Username": account.username,
                "DisplayName": account.display_name,
                "ProfileImage": account.profile_image,
            }));
        }
    }
    cards.sort_by_key(|v| v["AccountId"].as_i64().unwrap_or(0));
    ok(cards)
}

fn target_from_request(headers: &HeaderMap, uri: &Uri, body: &[u8]) -> Option<i64> {
    if let Some(v) = query_get(uri.query(), "id").or_else(|| query_get(uri.query(), "playerId")) {
        if let Ok(id) = v.trim().parse::<i64>() {
            return Some(id);
        }
    }
    let obj = parse_any_object(headers, body);
    json_i64(&obj, &["PlayerId", "playerId", "Id", "id"])
}

fn ack_flag(value: Value) -> ApiResult {
    let _ = value;
    ok(json!({ "Success": true, "Message": "" }))
}

async fn relationship_flag(
    state: &AppState,
    headers: &HeaderMap,
    uri: &Uri,
    body: &[u8],
    flag: &str,
    value: bool,
) -> ApiResult {
    let id = authed_id(state, headers).await?;
    let Some(target) = target_from_request(headers, uri, body) else {
        return ok(json!({ "error": "invalid player id" }));
    };
    if target <= 0 || target == id {
        return Err(ApiError::bad_request("invalid player id"));
    }
    let conn = schema(state).await?;
    let rel = set_rel_flag(&conn, id, target, flag, value)?;
    ack_flag(rel)
}

async fn relationship_mutation(
    state: &AppState,
    headers: &HeaderMap,
    uri: &Uri,
    body: &[u8],
    kind: &str,
) -> ApiResult {
    let id = authed_id(state, headers).await?;
    let Some(target) = target_from_request(headers, uri, body) else {
        return Err(ApiError::bad_request("invalid player id"));
    };
    if target <= 0 || target == id {
        return Err(ApiError::bad_request("invalid player id"));
    }
    let conn = schema(state).await?;
    let (a, _b) = match kind {
        "send" => send_friend_request(&conn, id, target)?,
        "accept" => accept_friend_request(&conn, id, target)?,
        "remove" => remove_friend(&conn, id, target)?,
        _ => add_friend(&conn, id, target)?,
    };
    ok(a)
}

async fn relationship_send(State(s): State<AppState>, h: HeaderMap, u: Uri, b: Bytes) -> ApiResult {
    relationship_mutation(&s, &h, &u, &b, "send").await
}
async fn relationship_accept(
    State(s): State<AppState>,
    h: HeaderMap,
    u: Uri,
    b: Bytes,
) -> ApiResult {
    relationship_mutation(&s, &h, &u, &b, "accept").await
}
async fn relationship_remove(
    State(s): State<AppState>,
    h: HeaderMap,
    u: Uri,
    b: Bytes,
) -> ApiResult {
    relationship_mutation(&s, &h, &u, &b, "remove").await
}
async fn relationship_add(State(s): State<AppState>, h: HeaderMap, u: Uri, b: Bytes) -> ApiResult {
    relationship_mutation(&s, &h, &u, &b, "add").await
}
async fn relationship_ignore(
    State(s): State<AppState>,
    h: HeaderMap,
    u: Uri,
    b: Bytes,
) -> ApiResult {
    relationship_flag(&s, &h, &u, &b, "ignored", true).await
}
async fn relationship_unignore(
    State(s): State<AppState>,
    h: HeaderMap,
    u: Uri,
    b: Bytes,
) -> ApiResult {
    relationship_flag(&s, &h, &u, &b, "ignored", false).await
}
async fn relationship_mute(State(s): State<AppState>, h: HeaderMap, u: Uri, b: Bytes) -> ApiResult {
    relationship_flag(&s, &h, &u, &b, "muted", true).await
}
async fn relationship_unmute(
    State(s): State<AppState>,
    h: HeaderMap,
    u: Uri,
    b: Bytes,
) -> ApiResult {
    relationship_flag(&s, &h, &u, &b, "muted", false).await
}
async fn relationship_favorite(
    State(s): State<AppState>,
    h: HeaderMap,
    u: Uri,
    b: Bytes,
) -> ApiResult {
    relationship_flag(&s, &h, &u, &b, "favorited", true).await
}
async fn relationship_unfavorite(
    State(s): State<AppState>,
    h: HeaderMap,
    u: Uri,
    b: Bytes,
) -> ApiResult {
    relationship_flag(&s, &h, &u, &b, "favorited", false).await
}

async fn relationships_voice_volume(
    State(state): State<AppState>,
    headers: HeaderMap,
    body: Bytes,
) -> ApiResult {
    let id = authed_id(&state, &headers).await?;
    let obj = body_json(&body);
    let Some(obj) = obj.as_object() else {
        return Err(ApiError::bad_request("invalid player id"));
    };
    let target = json_i64(obj, &["PlayerId"]).unwrap_or(0);
    if target <= 0 || target == id {
        return Err(ApiError::bad_request("invalid player id"));
    }
    let Some(volume) = json_i64(obj, &["VoiceVolume"]) else {
        return Err(ApiError::bad_request("invalid voice volume"));
    };
    let clamped = volume.clamp(0, 200);
    let conn = schema(&state).await?;
    ok(set_voice_volume(&conn, id, target, clamped)?)
}

// ---------------------------------------------------------------------------
// Direct messages / stored notifications
// ---------------------------------------------------------------------------

const SENDABLE_MESSAGE_TYPES: &[i64] = &[1, 2, 10, 11, 30, 41];
const MAX_NOTIFICATIONS_PER_PLAYER: i64 = 20;
const MESSAGE_BURST_LIMIT: i64 = 10;
const MESSAGE_BURST_WINDOW_SECONDS: i64 = 10;

/// Strip astral characters and the literal `\Uxxxxxxxx` escapes that spell them. The
/// client crashes when asked to draw them, so upstream scrubs them on send and read.
fn remove_unrenderable_text(input: &str) -> String {
    let escaped = remove_unicode_escape_sequences(input);
    escaped.chars().filter(|c| (*c as u32) <= 0xFFFF).collect()
}

fn remove_unicode_escape_sequences(input: &str) -> String {
    let chars: Vec<char> = input.chars().collect();
    let mut out = String::with_capacity(input.len());
    let mut i = 0;
    while i < chars.len() {
        if chars[i] == '\\' && i + 1 < chars.len() && (chars[i + 1] == 'U' || chars[i + 1] == 'u') {
            let need = if chars[i + 1] == 'U' { 8 } else { 4 };
            let mut j = i + 2;
            let mut count = 0;
            while j < chars.len() && count < need && chars[j].is_ascii_hexdigit() {
                j += 1;
                count += 1;
            }
            let code = if count == need {
                u32::from_str_radix(&chars[i + 2..j].iter().collect::<String>(), 16).ok()
            } else {
                None
            };
            if code.is_some_and(|c| c > 0xFFFF) {
                i = j;
                continue;
            }
        }
        out.push(chars[i]);
        i += 1;
    }
    out
}

fn notif_json(
    from: i64,
    to: i64,
    typ: i64,
    data: Option<&str>,
    room_id: Option<i64>,
    event_id: Option<i64>,
    id: i64,
    sent_time: &str,
) -> Value {
    json!({
        "Id": id,
        "FromPlayerId": from,
        "ToPlayerId": to,
        "SentTime": sent_time,
        "Type": typ,
        "Data": data,
        "RoomId": room_id,
        "PlayerEventId": event_id,
    })
}

fn create_notification(
    conn: &Connection,
    from: i64,
    to: i64,
    typ: i64,
    data: Option<&str>,
    room_id: Option<i64>,
    event_id: Option<i64>,
) -> rusqlite::Result<Value> {
    let sent_time = now_iso();
    conn.execute(
        "INSERT INTO api_notif (from_player_id, to_player_id, type, data, room_id, player_event_id, sent_time)
         VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7)",
        params![from, to, typ, data, room_id, event_id, sent_time],
    )?;
    let id = conn.last_insert_rowid();
    conn.execute(
        "DELETE FROM api_notif WHERE to_player_id = ?1 AND notification_id NOT IN (
            SELECT notification_id FROM api_notif WHERE to_player_id = ?1 ORDER BY notification_id DESC LIMIT ?2
         )",
        params![to, MAX_NOTIFICATIONS_PER_PLAYER],
    )?;
    Ok(notif_json(
        from, to, typ, data, room_id, event_id, id, &sent_time,
    ))
}

fn notification_from_row(row: &rusqlite::Row<'_>) -> rusqlite::Result<Value> {
    Ok(notif_json(
        row.get(0)?,
        row.get(1)?,
        row.get(2)?,
        row.get::<_, Option<String>>(3)?.as_deref(),
        row.get(4)?,
        row.get(5)?,
        row.get(6)?,
        &row.get::<_, String>(7)?,
    ))
}

fn over_message_burst(conn: &Connection, sender: i64) -> rusqlite::Result<bool> {
    let since = DateTime::<Utc>::from_timestamp(now_secs() - MESSAGE_BURST_WINDOW_SECONDS, 0)
        .map(|d| d.to_rfc3339_opts(SecondsFormat::Millis, true))
        .unwrap_or_default();
    let count: i64 = conn.query_row(
        "SELECT COUNT(*) FROM api_notif WHERE from_player_id = ?1 AND sent_time > ?2 AND type IN (1, 2, 10, 11, 30, 41)",
        params![sender, since],
        |row| row.get(0),
    )?;
    Ok(count >= MESSAGE_BURST_LIMIT)
}

async fn message_send(State(state): State<AppState>, headers: HeaderMap, body: Bytes) -> ApiResult {
    let Some(from) = optional_claims(&state, &headers).and_then(|c| c.account_id()) else {
        return Ok(internal_unauthorized());
    };
    let fields = match parse_body_fields(&headers, &body) {
        Ok(f) => f,
        Err(_) => {
            return Ok(err_envelope(
                StatusCode::BAD_REQUEST,
                "Invalid message type",
            ));
        }
    };
    let Some(to) = field(&fields, &["ToPlayerId"]).and_then(|v| v.trim().parse::<i64>().ok())
    else {
        return Ok(err_envelope(
            StatusCode::BAD_REQUEST,
            "ToPlayerId is required",
        ));
    };
    let Some(typ) = field(&fields, &["Type"])
        .and_then(|v| v.trim().parse::<i64>().ok())
        .filter(|t| SENDABLE_MESSAGE_TYPES.contains(t))
    else {
        return Ok(err_envelope(
            StatusCode::BAD_REQUEST,
            "Invalid message type",
        ));
    };
    let data = remove_unrenderable_text(field(&fields, &["Data"]).unwrap_or(""));
    let conn = schema(&state).await?;
    if over_message_burst(&conn, from)? {
        return Ok(err_envelope(
            StatusCode::TOO_MANY_REQUESTS,
            "You are sending messages too quickly!",
        ));
    }
    create_notification(&conn, from, to, typ, Some(&data), None, None)?;
    ok(json!({ "success": true, "error": "" }))
}

async fn message_send_multiple(
    State(state): State<AppState>,
    headers: HeaderMap,
    body: Bytes,
) -> ApiResult {
    let Some(from) = optional_claims(&state, &headers).and_then(|c| c.account_id()) else {
        return Ok(internal_unauthorized());
    };
    let obj = body_json(&body);
    let Some(obj) = obj.as_object() else {
        return Ok(err_envelope(
            StatusCode::BAD_REQUEST,
            "ToPlayerIds is required",
        ));
    };
    let mut recipients = Vec::new();
    if let Some(Value::Array(values)) = obj.get("ToPlayerIds") {
        for v in values {
            let id = match v {
                Value::Number(n) => n.as_i64(),
                Value::String(s) => s.trim().parse::<i64>().ok(),
                _ => None,
            };
            if let Some(id) = id.filter(|id| *id > 0) {
                if !recipients.contains(&id) {
                    recipients.push(id);
                }
            }
        }
    }
    if recipients.is_empty() {
        return Ok(err_envelope(
            StatusCode::BAD_REQUEST,
            "ToPlayerIds is required",
        ));
    }
    let Some(typ) = obj
        .get("Type")
        .and_then(|v| match v {
            Value::Number(n) => n.as_i64(),
            Value::String(s) => s.trim().parse::<i64>().ok(),
            _ => None,
        })
        .filter(|t| SENDABLE_MESSAGE_TYPES.contains(t))
    else {
        return Ok(err_envelope(
            StatusCode::BAD_REQUEST,
            "Invalid message type",
        ));
    };
    let data = remove_unrenderable_text(obj.get("Data").and_then(Value::as_str).unwrap_or(""));
    let conn = schema(&state).await?;
    if over_message_burst(&conn, from)? {
        return Ok(err_envelope(
            StatusCode::TOO_MANY_REQUESTS,
            "You are sending messages too quickly!",
        ));
    }
    for to in recipients {
        create_notification(&conn, from, to, typ, Some(&data), None, None)?;
    }
    ok(json!({ "success": true, "error": "" }))
}

async fn message_inbox(State(state): State<AppState>, headers: HeaderMap) -> ApiResult {
    let Some(id) = optional_claims(&state, &headers).and_then(|c| c.account_id()) else {
        return Ok(internal_unauthorized());
    };
    let conn = schema(&state).await?;
    let mut stmt = conn.prepare(
        "SELECT from_player_id, to_player_id, type, data, room_id, player_event_id, notification_id, sent_time
         FROM api_notif WHERE to_player_id = ?1 ORDER BY notification_id DESC LIMIT ?2",
    )?;
    let rows = stmt.query_map(
        params![id, MAX_NOTIFICATIONS_PER_PLAYER],
        notification_from_row,
    )?;
    let mut out = Vec::new();
    for row in rows {
        let mut value = row?;
        if let Some(Value::String(data)) = value.get("Data") {
            let scrubbed = remove_unrenderable_text(data);
            value["Data"] = json!(scrubbed);
        }
        out.push(value);
    }
    ok(out)
}

async fn message_delete(
    State(state): State<AppState>,
    headers: HeaderMap,
    body: Bytes,
) -> ApiResult {
    let Some(id) = optional_claims(&state, &headers).and_then(|c| c.account_id()) else {
        return Ok(internal_unauthorized());
    };
    let body = body_json(&body);
    let raw = match &body {
        Value::Array(arr) => arr.clone(),
        Value::Object(obj) => obj
            .get("MessageIds")
            .and_then(Value::as_array)
            .cloned()
            .unwrap_or_default(),
        _ => Vec::new(),
    };
    let ids: Vec<i64> = raw
        .iter()
        .filter_map(|v| match v {
            Value::Number(n) => n.as_i64(),
            Value::String(s) => s.trim().parse::<i64>().ok(),
            _ => None,
        })
        .collect();
    if !ids.is_empty() {
        let conn = schema(&state).await?;
        for notification_id in ids {
            conn.execute(
                "DELETE FROM api_notif WHERE to_player_id = ?1 AND notification_id = ?2",
                params![id, notification_id],
            )?;
        }
    }
    Ok(StatusCode::OK.into_response())
}

async fn friend_online_status(State(state): State<AppState>, headers: HeaderMap) -> ApiResult {
    let Some(id) = optional_claims(&state, &headers).and_then(|c| c.account_id()) else {
        return Ok(internal_unauthorized());
    };
    let conn = schema(&state).await?;
    let count: i64 = conn.query_row(
        "SELECT COUNT(DISTINCT friend_id) FROM (
            SELECT CASE WHEN r.requester_id = ?1 THEN r.target_id ELSE r.requester_id END AS friend_id
            FROM api_rel r WHERE r.relationship_type = 3 AND (r.requester_id = ?1 OR r.target_id = ?1)
         ) f JOIN presence p ON p.account_id = f.friend_id
         WHERE COALESCE(json_extract(p.data, '$.expiresAt'), 0) > ?2",
        params![id, now_secs()],
        |row| row.get(0),
    )?;
    ok(json!({ "success": true, "value": { "FriendsOnlineCount": count } }))
}

async fn favorite_friend_online_status(
    State(_state): State<AppState>,
    _headers: HeaderMap,
) -> ApiResult {
    ok(json!([]))
}

// ---------------------------------------------------------------------------
// Player events
// ---------------------------------------------------------------------------

fn parse_rfc3339(value: &str) -> Option<DateTime<Utc>> {
    DateTime::parse_from_rfc3339(value.trim())
        .ok()
        .map(|d| d.with_timezone(&Utc))
}

fn normalize_time(value: &str) -> Option<String> {
    parse_rfc3339(value).map(|d| d.to_rfc3339_opts(SecondsFormat::Secs, true))
}

fn now_event_time() -> String {
    DateTime::<Utc>::from_timestamp(now_secs(), 0)
        .unwrap_or_else(Utc::now)
        .to_rfc3339_opts(SecondsFormat::Secs, true)
}

fn glyph_len(s: &str) -> usize {
    s.chars().count()
}

fn event_tags(conn: &Connection, event_id: i64) -> rusqlite::Result<Vec<(String, i64)>> {
    let mut stmt = conn.prepare(
        "SELECT tag, type FROM api_event_tags WHERE event_id = ?1 ORDER BY ord ASC, rowid ASC",
    )?;
    let rows = stmt.query_map(params![event_id], |row| Ok((row.get(0)?, row.get(1)?)))?;
    rows.collect()
}

fn set_event_tags(
    conn: &Connection,
    event_id: i64,
    tags: &[(String, i64)],
) -> rusqlite::Result<()> {
    conn.execute(
        "DELETE FROM api_event_tags WHERE event_id = ?1",
        params![event_id],
    )?;
    for (i, (tag, typ)) in tags.iter().enumerate() {
        conn.execute(
            "INSERT OR REPLACE INTO api_event_tags (event_id, tag, type, ord) VALUES (?1, ?2, ?3, ?4)",
            params![event_id, tag, typ, i as i64],
        )?;
    }
    Ok(())
}

/// Parse a `Tags` value from an event write. Strings and `{tag,type}` / `{Tag,Type}`
/// objects are both accepted, lowercased, deduplicated and stripped of a leading `#`.
fn parse_tags_input(raw: &Value) -> Option<Vec<(String, i64)>> {
    let Value::Array(arr) = raw else { return None };
    let mut out: Vec<(String, i64)> = Vec::new();
    for entry in arr {
        let (name, typ) = match entry {
            Value::String(s) => (Some(s.as_str()), 0),
            Value::Object(obj) => (
                json_str(obj, &["tag", "Tag"]),
                json_i64(obj, &["type", "Type"]).unwrap_or(0),
            ),
            _ => (None, 0),
        };
        let Some(name) = name else { continue };
        let tag = name.trim().trim_start_matches('#').to_ascii_lowercase();
        if tag.is_empty() {
            continue;
        }
        if let Some(existing) = out.iter_mut().find(|(t, _)| *t == tag) {
            existing.1 = typ;
        } else {
            out.push((tag, typ));
        }
    }
    Some(out)
}

fn event_body_map(body: &Value) -> Map<String, Value> {
    let outer = body.as_object().cloned().unwrap_or_default();
    match outer.get("PlayerEvent") {
        Some(Value::Object(nested)) => nested.clone(),
        _ => outer,
    }
}

fn event_get_event(conn: &Connection, event_id: i64) -> rusqlite::Result<Option<Value>> {
    let data: Option<String> = conn
        .query_row(
            "SELECT data FROM player_events WHERE event_id = ?1",
            params![event_id],
            |row| row.get(0),
        )
        .optional()?;
    let Some(data) = data else { return Ok(None) };
    let mut ev: Value = serde_json::from_str(&data).unwrap_or(Value::Null);
    if !ev.is_object() {
        return Ok(None);
    }
    let broadcast: Option<i64> = conn
        .query_row(
            "SELECT room_instance_id FROM api_event_broadcast WHERE event_id = ?1",
            params![event_id],
            |row| row.get(0),
        )
        .optional()?;
    if let Some(obj) = ev.as_object_mut() {
        obj.insert("BroadcastingRoomInstanceId".into(), json!(broadcast));
    }
    Ok(Some(ev))
}

fn save_event(conn: &Connection, event: &Value) -> rusqlite::Result<()> {
    let id = event["PlayerEventId"].as_i64().unwrap_or(0);
    let mut stored = event.clone();
    if let Some(obj) = stored.as_object_mut() {
        obj.remove("Tags");
        obj.remove("tags");
        obj.remove("BroadcastingRoomInstanceId");
    }
    conn.execute(
        "INSERT INTO player_events (event_id, data) VALUES (?1, ?2)
         ON CONFLICT(event_id) DO UPDATE SET data = excluded.data",
        params![id, stored.to_string()],
    )?;
    Ok(())
}

fn event_base(ev: &Value) -> Value {
    let mut base = ev.clone();
    if let Some(obj) = base.as_object_mut() {
        obj.remove("State");
        obj.remove("Tags");
        obj.remove("tags");
        let image = obj.get("ImageName").and_then(Value::as_str).unwrap_or("");
        obj.insert("ImageName".into(), json!(image));
        if !obj.contains_key("BroadcastingRoomInstanceId") {
            obj.insert("BroadcastingRoomInstanceId".into(), Value::Null);
        }
    }
    base
}

fn event_envelope(ev: &Value, tags: &[(String, i64)], paired_tags: bool) -> Value {
    let mut base = event_base(ev);
    let names: Vec<Value> = tags.iter().map(|(t, _)| json!(t)).collect();
    let carried = if paired_tags {
        tags.iter()
            .map(|(t, typ)| json!({ "Tag": t, "Type": typ }))
            .collect()
    } else {
        names.clone()
    };
    if let Some(obj) = base.as_object_mut() {
        obj.insert("Tags".into(), Value::Array(carried));
    }
    json!({
        "PlayerEvent": base,
        "Result": 0,
        "TagModifyResult": { "Result": 0, "Tags": names },
    })
}

fn event_record(ev: &Value, tags: &[(String, i64)], include_details: bool) -> Value {
    let mut out = ev.clone();
    if include_details {
        if let Some(obj) = out.as_object_mut() {
            obj.insert(
                "tags".into(),
                Value::Array(
                    tags.iter()
                        .map(|(t, typ)| json!({ "tag": t, "type": typ }))
                        .collect(),
                ),
            );
        }
    }
    out
}

fn event_result_for(ev: &Value, tags: &[(String, i64)], build: &str) -> Value {
    event_envelope(ev, tags, build > GAME_VERSION)
}

async fn event_payload_value(conn: &Connection, ev: &Value) -> Value {
    let id = ev["PlayerEventId"].as_i64().unwrap_or(0);
    let tags = event_tags(conn, id).unwrap_or_default();
    event_record(ev, &tags, false)
}

fn event_attendee_count(conn: &Connection, event_id: i64) -> rusqlite::Result<i64> {
    conn.query_row(
        "SELECT COUNT(*) FROM player_event_attendees WHERE event_id = ?1 AND COALESCE(json_extract(data, '$.Type'), -1) = 0",
        params![event_id],
        |row| row.get(0),
    )
}

fn refresh_attendee_count(conn: &Connection, event_id: i64) -> rusqlite::Result<()> {
    let count = event_attendee_count(conn, event_id)?;
    if let Some(mut ev) = event_get_event(conn, event_id)? {
        if let Some(obj) = ev.as_object_mut() {
            obj.insert("AttendeeCount".into(), json!(count));
        }
        save_event(conn, &ev)?;
    }
    Ok(())
}

fn new_event_id(conn: &Connection) -> rusqlite::Result<i64> {
    conn.execute("INSERT INTO api_event_seq DEFAULT VALUES", [])?;
    Ok(conn.last_insert_rowid())
}

fn insert_event_attendee(
    conn: &Connection,
    event_id: i64,
    player_id: i64,
    typ: i64,
) -> rusqlite::Result<i64> {
    // One RSVP per player. `rowid` stays stable when the answer changes.
    let existing: Option<i64> = conn
        .query_row(
            "SELECT rowid FROM player_event_attendees WHERE event_id = ?1 AND account_id = ?2",
            params![event_id, player_id],
            |row| row.get(0),
        )
        .optional()?;
    let responded = now_event_time();
    match existing {
        Some(rowid) => {
            conn.execute(
                "UPDATE player_event_attendees SET data = ?2 WHERE rowid = ?1",
                params![
                    rowid,
                    json!({ "PlayerId": player_id, "Type": typ, "CreatedAt": responded })
                        .to_string()
                ],
            )?;
            Ok(rowid)
        }
        None => {
            conn.execute(
                "INSERT INTO player_event_attendees (event_id, account_id, data) VALUES (?1, ?2, ?3)",
                params![event_id, player_id, json!({ "PlayerId": player_id, "Type": typ, "CreatedAt": responded }).to_string()],
            )?;
            Ok(conn.last_insert_rowid())
        }
    }
}

fn validate_event_window(start: &str, end: &str) -> bool {
    let (Some(s), Some(e)) = (parse_rfc3339(start), parse_rfc3339(end)) else {
        return true;
    };
    if e < s {
        return false;
    }
    if (e - s) > Duration::hours(24) {
        return false;
    }
    true
}

fn event_default_from_body(
    conn: &Connection,
    creator: i64,
    body: &Value,
) -> Result<(Value, Vec<(String, i64)>), ApiError> {
    let obj = event_body_map(body);
    let name_raw = json_str(&obj, &["Name"]).unwrap_or("");
    let name = name_raw.trim();
    let name = if name.is_empty() {
        "Untitled Event"
    } else {
        name
    };
    if glyph_len(name) > MAX_EVENT_NAME_LENGTH {
        return Err(ApiError::new(StatusCode::BAD_REQUEST, ""));
    }
    let description = json_str(&obj, &["Description"]).unwrap_or("");
    if glyph_len(description) > MAX_EVENT_DESCRIPTION_LENGTH {
        return Err(ApiError::new(StatusCode::BAD_REQUEST, ""));
    }
    let start = json_str(&obj, &["StartTime"])
        .and_then(normalize_time)
        .unwrap_or_else(now_event_time);
    let end = match json_str(&obj, &["EndTime"]).and_then(normalize_time) {
        Some(e) => e,
        None => {
            let start_dt = parse_rfc3339(&start).unwrap_or_else(Utc::now);
            (start_dt + Duration::hours(1)).to_rfc3339_opts(SecondsFormat::Secs, true)
        }
    };
    if !validate_event_window(&start, &end) {
        return Err(ApiError::new(StatusCode::BAD_REQUEST, ""));
    }
    let image = match obj.get("ImageName") {
        Some(Value::String(s)) if !s.is_empty() => json!(s),
        _ => Value::Null,
    };
    let id = new_event_id(conn)?;
    let event = json!({
        "PlayerEventId": id,
        "CreatorPlayerId": creator,
        "ImageName": image,
        "RoomId": json_i64(&obj, &["RoomId"]).unwrap_or(0),
        "SubRoomId": obj.get("SubRoomId").and_then(Value::as_i64),
        "ClubId": obj.get("ClubId").and_then(Value::as_i64),
        "Name": name,
        "Description": description,
        "StartTime": start,
        "EndTime": end,
        "AttendeeCount": 1,
        "State": 0,
        "Accessibility": json_i64(&obj, &["Accessibility"]).unwrap_or(1),
        "IsMultiInstance": json_bool(&obj, &["IsMultiInstance"]).unwrap_or(false),
        "SupportMultiInstanceRoomChat": json_bool(&obj, &["SupportMultiInstanceRoomChat"]).unwrap_or(false),
        "DefaultBroadcastPermissions": json_i64(&obj, &["DefaultBroadcastPermissions"]).unwrap_or(0),
        "CanRequestBroadcastPermissions": json_i64(&obj, &["CanRequestBroadcastPermissions"]).unwrap_or(0),
    });
    save_event(conn, &event)?;
    insert_event_attendee(conn, id, creator, 0)?;
    let tags = obj
        .get("Tags")
        .and_then(parse_tags_input)
        .unwrap_or_default();
    set_event_tags(conn, id, &tags)?;
    Ok((event, tags))
}

fn apply_event_update(
    conn: &Connection,
    mut ev: Value,
    body: &Value,
) -> Result<(Value, Option<Vec<(String, i64)>>), ApiError> {
    let obj = event_body_map(body);
    let has = |key: &str| obj.contains_key(key);
    let edit = ev.as_object_mut().expect("event object");
    if has("Name") {
        let name = json_str(&obj, &["Name"]).unwrap_or("").trim().to_string();
        if name.is_empty() || glyph_len(&name) > MAX_EVENT_NAME_LENGTH {
            return Err(ApiError::new(StatusCode::BAD_REQUEST, ""));
        }
        edit.insert("Name".into(), json!(name));
    }
    if has("Description") {
        let desc = json_str(&obj, &["Description"]).unwrap_or("").to_string();
        if glyph_len(&desc) > MAX_EVENT_DESCRIPTION_LENGTH {
            return Err(ApiError::new(StatusCode::BAD_REQUEST, ""));
        }
        edit.insert("Description".into(), json!(desc));
    }
    if has("ImageName") {
        match obj.get("ImageName") {
            Some(Value::String(s)) if !s.is_empty() => {
                edit.insert("ImageName".into(), json!(s));
            }
            _ => {
                edit.insert("ImageName".into(), Value::Null);
            }
        }
    }
    for key in [
        "RoomId",
        "SubRoomId",
        "ClubId",
        "Accessibility",
        "DefaultBroadcastPermissions",
        "CanRequestBroadcastPermissions",
    ] {
        if has(key) {
            match obj.get(key) {
                Some(Value::Null) if key == "SubRoomId" || key == "ClubId" => {
                    edit.insert(key.into(), Value::Null);
                }
                Some(v) => {
                    let parsed = if matches!(
                        key,
                        "Accessibility"
                            | "RoomId"
                            | "SubRoomId"
                            | "ClubId"
                            | "DefaultBroadcastPermissions"
                            | "CanRequestBroadcastPermissions"
                    ) {
                        match v {
                            Value::Number(n) => n.as_i64(),
                            Value::String(s) => s.trim().parse::<i64>().ok(),
                            _ => None,
                        }
                    } else {
                        None
                    };
                    if let Some(n) = parsed {
                        edit.insert(key.into(), json!(n));
                    }
                }
                None => {}
            }
        }
    }
    for key in ["IsMultiInstance", "SupportMultiInstanceRoomChat"] {
        if has(key) {
            if let Some(b) = json_bool(&obj, &[key]) {
                edit.insert(key.into(), json!(b));
            }
        }
    }
    if has("StartTime") {
        let Some(t) = json_str(&obj, &["StartTime"]).and_then(normalize_time) else {
            return Err(ApiError::new(StatusCode::BAD_REQUEST, ""));
        };
        edit.insert("StartTime".into(), json!(t));
    }
    if has("EndTime") {
        let Some(t) = json_str(&obj, &["EndTime"]).and_then(normalize_time) else {
            return Err(ApiError::new(StatusCode::BAD_REQUEST, ""));
        };
        edit.insert("EndTime".into(), json!(t));
    }
    let start = edit
        .get("StartTime")
        .and_then(Value::as_str)
        .unwrap_or("")
        .to_string();
    let end = edit
        .get("EndTime")
        .and_then(Value::as_str)
        .unwrap_or("")
        .to_string();
    if !validate_event_window(&start, &end) {
        return Err(ApiError::new(StatusCode::BAD_REQUEST, ""));
    }
    save_event(conn, &ev)?;
    let tags = if let Some(raw) = obj.get("Tags") {
        let parsed =
            parse_tags_input(raw).ok_or_else(|| ApiError::new(StatusCode::BAD_REQUEST, ""))?;
        set_event_tags(conn, ev["PlayerEventId"].as_i64().unwrap_or(0), &parsed)?;
        Some(parsed)
    } else {
        None
    };
    ev = event_get_event(conn, ev["PlayerEventId"].as_i64().unwrap_or(0))?.unwrap_or(ev);
    Ok((ev, tags))
}

fn event_is_finished(ev: &Value) -> bool {
    ev.get("EndTime")
        .and_then(Value::as_str)
        .and_then(parse_rfc3339)
        .map(|e| e < Utc::now())
        .unwrap_or(false)
}

fn event_is_live(ev: &Value) -> bool {
    let now = Utc::now();
    let start = ev
        .get("StartTime")
        .and_then(Value::as_str)
        .and_then(parse_rfc3339);
    let end = ev
        .get("EndTime")
        .and_then(Value::as_str)
        .and_then(parse_rfc3339);
    matches!((start, end), (Some(s), Some(e)) if s <= now && now <= e)
}

fn event_public(ev: &Value) -> bool {
    ev.get("Accessibility").and_then(Value::as_i64).unwrap_or(1) == 1
}

fn all_events(conn: &Connection) -> rusqlite::Result<Vec<Value>> {
    let mut stmt = conn.prepare("SELECT event_id FROM player_events ORDER BY event_id ASC")?;
    let ids: Vec<i64> = stmt
        .query_map([], |row| row.get(0))?
        .collect::<Result<_, _>>()?;
    let mut out = Vec::new();
    for id in ids {
        if let Some(ev) = event_get_event(conn, id)? {
            out.push(ev);
        }
    }
    Ok(out)
}

fn event_sort_soonest(events: &mut [Value]) {
    events.sort_by(|a, b| {
        a["StartTime"]
            .as_str()
            .unwrap_or("")
            .cmp(b["StartTime"].as_str().unwrap_or(""))
    });
}

fn event_sort_latest(events: &mut [Value]) {
    events.sort_by(|a, b| {
        b["StartTime"]
            .as_str()
            .unwrap_or("")
            .cmp(a["StartTime"].as_str().unwrap_or(""))
    });
}

fn event_take(uri: &Uri) -> usize {
    query_get(uri.query(), "take")
        .and_then(|s| s.parse::<i64>().ok())
        .unwrap_or(50)
        .clamp(1, 50) as usize
}

async fn events_feed(State(state): State<AppState>, uri: Uri) -> ApiResult {
    let conn = schema(&state).await?;
    let mut events: Vec<Value> = all_events(&conn)?
        .into_iter()
        .filter(|e| event_public(e) && !event_is_finished(e))
        .collect();
    event_sort_soonest(&mut events);
    let skip = query_get(uri.query(), "skip")
        .and_then(|s| s.parse::<usize>().ok())
        .unwrap_or(0);
    let take = event_take(&uri);
    ok(events
        .into_iter()
        .skip(skip)
        .take(take)
        .map(|e| event_base(&e))
        .collect::<Vec<_>>())
}

async fn events_all(State(state): State<AppState>, headers: HeaderMap) -> ApiResult {
    let Some(id) = optional_claims(&state, &headers).and_then(|c| c.account_id()) else {
        return Ok(internal_unauthorized());
    };
    let conn = schema(&state).await?;
    let events = all_events(&conn)?;
    let mut created: Vec<Value> = events
        .iter()
        .filter(|e| e["CreatorPlayerId"].as_i64() == Some(id))
        .cloned()
        .collect();
    event_sort_soonest(&mut created);
    if created.len() > 50 {
        created = created.split_off(created.len() - 50);
    }

    let mut responses: Vec<(i64, Value, Value)> = Vec::new();
    let mut stmt = conn.prepare(
        "SELECT event_id, rowid, data FROM player_event_attendees WHERE account_id = ?1",
    )?;
    let rows = stmt.query_map(params![id], |row| {
        Ok((
            row.get::<_, i64>(0)?,
            row.get::<_, i64>(1)?,
            row.get::<_, String>(2)?,
        ))
    })?;
    for row in rows {
        let (event_id, rowid, data) = row?;
        if let Some(ev) = events
            .iter()
            .find(|e| e["PlayerEventId"].as_i64() == Some(event_id))
        {
            let d: Value = serde_json::from_str(&data).unwrap_or(json!({}));
            let typ = d.get("Type").and_then(Value::as_i64).unwrap_or(3);
            let created_at = d
                .get("CreatedAt")
                .and_then(Value::as_str)
                .unwrap_or("")
                .to_string();
            let response = json!({
                "PlayerEventResponseId": rowid,
                "PlayerEventId": event_id,
                "PlayerId": id,
                "CreatedAt": created_at,
                "Type": typ,
            });
            let record = event_payload_value_sync(&conn, ev);
            responses.push((event_id, record, response));
        }
    }
    responses.sort_by(|a, b| {
        a.1["StartTime"]
            .as_str()
            .unwrap_or("")
            .cmp(b.1["StartTime"].as_str().unwrap_or(""))
    });
    if responses.len() > 50 {
        responses = responses.split_off(responses.len() - 50);
    }
    let responses_json: Vec<Value> = responses
        .into_iter()
        .map(|(_, ev, resp)| json!({ "PlayerEvent": ev, "PlayerEventResponse": resp }))
        .collect();
    ok(
        json!({ "Created": created.iter().map(|e| event_payload_value_sync(&conn, e)).collect::<Vec<_>>(), "Responses": responses_json }),
    )
}

fn event_payload_value_sync(conn: &Connection, ev: &Value) -> Value {
    let id = ev["PlayerEventId"].as_i64().unwrap_or(0);
    let tags = event_tags(conn, id).unwrap_or_default();
    event_record(ev, &tags, false)
}

async fn events_all_player(
    State(state): State<AppState>,
    Path(player_id): Path<String>,
) -> ApiResult {
    let player_id: i64 = player_id.parse().unwrap_or(0);
    let conn = schema(&state).await?;
    let events = all_events(&conn)?;
    let mut created: Vec<Value> = events
        .iter()
        .filter(|e| {
            e["CreatorPlayerId"].as_i64() == Some(player_id)
                && event_public(e)
                && !event_is_finished(e)
        })
        .cloned()
        .collect();
    event_sort_soonest(&mut created);
    let mut responses: Vec<Value> = Vec::new();
    let mut stmt = conn.prepare(
        "SELECT event_id, rowid, data FROM player_event_attendees WHERE account_id = ?1",
    )?;
    let rows = stmt.query_map(params![player_id], |row| {
        Ok((
            row.get::<_, i64>(0)?,
            row.get::<_, i64>(1)?,
            row.get::<_, String>(2)?,
        ))
    })?;
    for row in rows {
        let (event_id, rowid, data) = row?;
        let d: Value = serde_json::from_str(&data).unwrap_or(json!({}));
        if d.get("Type").and_then(Value::as_i64) != Some(0) {
            continue;
        }
        if let Some(ev) = events
            .iter()
            .find(|e| e["PlayerEventId"].as_i64() == Some(event_id))
        {
            if event_public(ev) && !event_is_finished(ev) {
                let record = event_base(ev);
                responses.push(json!({
                    "PlayerEvent": record,
                    "PlayerEventResponse": {
                        "PlayerEventResponseId": rowid,
                        "PlayerEventId": event_id,
                        "PlayerId": player_id,
                        "CreatedAt": d.get("CreatedAt").and_then(Value::as_str).unwrap_or(""),
                        "Type": 0,
                    }
                }));
            }
        }
    }
    responses.sort_by(|a, b| {
        a["PlayerEvent"]["StartTime"]
            .as_str()
            .unwrap_or("")
            .cmp(b["PlayerEvent"]["StartTime"].as_str().unwrap_or(""))
    });
    if created.len() > 50 {
        created.truncate(50);
    }
    if responses.len() > 50 {
        responses.truncate(50);
    }
    ok(
        json!({ "Created": created.iter().map(|e| event_base(e)).collect::<Vec<_>>(), "Responses": responses }),
    )
}

async fn events_tagfilters(State(state): State<AppState>, headers: HeaderMap) -> ApiResult {
    if optional_claims(&state, &headers)
        .and_then(|c| c.account_id())
        .is_none()
    {
        return Ok(internal_unauthorized());
    }
    ok(json!({
        "PinnedFilters": ["workshops", "celebration", "game", "meetup", "performance", "coop", "grandopening", "class", "competition"],
        "PopularFilters": ["workshops", "celebration", "class", "coop", "competition", "game", "grandopening", "meetup", "performance"],
        "TrendingFilters": null,
    }))
}

async fn events_clubs(State(state): State<AppState>, uri: Uri) -> ApiResult {
    let ids = parse_ids(&query_all(&uri, &["id"]));
    if ids.is_empty() {
        return ok(json!([]));
    }
    let conn = schema(&state).await?;
    let mut events: Vec<Value> = all_events(&conn)?
        .into_iter()
        .filter(|e| e["ClubId"].as_i64().is_some_and(|c| ids.contains(&c)))
        .collect();
    event_sort_soonest(&mut events);
    ok(events)
}

async fn events_club(
    State(state): State<AppState>,
    Path(club_id): Path<String>,
    uri: Uri,
) -> ApiResult {
    let club_id: i64 = club_id.parse().unwrap_or(0);
    let conn = schema(&state).await?;
    let mut events: Vec<Value> = all_events(&conn)?
        .into_iter()
        .filter(|e| e["ClubId"].as_i64() == Some(club_id))
        .collect();
    event_sort_soonest(&mut events);
    let total = events.len();
    let skip = query_get(uri.query(), "skip")
        .and_then(|s| s.parse::<usize>().ok())
        .unwrap_or(0);
    let take = event_take(&uri);
    ok(
        json!({ "Results": events.into_iter().skip(skip).take(take).collect::<Vec<_>>(), "TotalResults": total }),
    )
}

async fn events_room(State(state): State<AppState>, Path(room_id): Path<String>) -> ApiResult {
    let room_id: i64 = room_id.parse().unwrap_or(0);
    let conn = schema(&state).await?;
    let mut events: Vec<Value> = all_events(&conn)?
        .into_iter()
        .filter(|e| e["RoomId"].as_i64() == Some(room_id) && !event_is_finished(e))
        .collect();
    event_sort_soonest(&mut events);
    ok(events)
}

async fn events_searchlive(State(state): State<AppState>) -> ApiResult {
    let conn = schema(&state).await?;
    let mut events: Vec<Value> = all_events(&conn)?
        .into_iter()
        .filter(|e| event_public(e) && event_is_live(e))
        .collect();
    event_sort_soonest(&mut events);
    events.truncate(50);
    ok(events)
}

async fn events_search(State(state): State<AppState>, uri: Uri) -> ApiResult {
    let q = query_get(uri.query(), "query")
        .or_else(|| query_get(uri.query(), "q"))
        .or_else(|| query_get(uri.query(), "search"))
        .unwrap_or_default()
        .to_ascii_lowercase();
    let terms: Vec<&str> = q.split_whitespace().collect();
    let sort = query_get(uri.query(), "sort").unwrap_or_else(|| "StartTime".into());
    let skip = query_get(uri.query(), "skip")
        .and_then(|s| s.parse::<usize>().ok())
        .unwrap_or(0);
    let take = event_take(&uri);
    let conn = schema(&state).await?;
    let mut events: Vec<Value> = all_events(&conn)?
        .into_iter()
        .filter(|e| event_public(e) && !event_is_finished(e))
        .filter(|e| {
            let id = e["PlayerEventId"].as_i64().unwrap_or(0);
            let tags = event_tags(&conn, id).unwrap_or_default();
            let text = format!(
                "{} {}",
                e["Name"].as_str().unwrap_or(""),
                e["Description"].as_str().unwrap_or("")
            )
            .to_ascii_lowercase();
            terms.iter().all(|term| {
                if let Some(tag) = term.strip_prefix('#') {
                    tags.iter().any(|(t, _)| t == tag)
                } else {
                    text.contains(term)
                }
            })
        })
        .collect();
    if sort.eq_ignore_ascii_case("Attendance") {
        let counts: HashMap<i64, i64> = events
            .iter()
            .filter_map(|e| {
                let id = e["PlayerEventId"].as_i64()?;
                Some((id, event_attendee_count(&conn, id).unwrap_or(0)))
            })
            .collect();
        events.sort_by(|a, b| {
            let ca = counts
                .get(&a["PlayerEventId"].as_i64().unwrap_or(0))
                .copied()
                .unwrap_or(0);
            let cb = counts
                .get(&b["PlayerEventId"].as_i64().unwrap_or(0))
                .copied()
                .unwrap_or(0);
            cb.cmp(&ca).then_with(|| {
                a["StartTime"]
                    .as_str()
                    .unwrap_or("")
                    .cmp(b["StartTime"].as_str().unwrap_or(""))
            })
        });
    } else {
        event_sort_soonest(&mut events);
    }
    ok(events
        .into_iter()
        .skip(skip)
        .take(take)
        .map(|e| event_record(&e, &[], false))
        .collect::<Vec<_>>())
}

async fn events_bulk(
    State(state): State<AppState>,
    uri: Uri,
    headers: HeaderMap,
    body: Bytes,
) -> ApiResult {
    let mut raw = query_all(&uri, &["id"]);
    if !body.is_empty() {
        if let Ok(fields) = parse_body_fields(&headers, &body) {
            raw.extend(form_all(&fields, "Ids"));
            raw.extend(form_all(&fields, "ids"));
        }
    }
    let ids: Vec<i64> = parse_ids(&raw).into_iter().take(50).collect();
    let conn = schema(&state).await?;
    let mut out = Vec::new();
    for id in ids {
        if let Some(ev) = event_get_event(&conn, id)? {
            out.push(event_base(&ev));
        }
    }
    ok(out)
}

async fn event_create(State(state): State<AppState>, headers: HeaderMap, body: Bytes) -> ApiResult {
    let Some(id) = optional_claims(&state, &headers).and_then(|c| c.account_id()) else {
        return Ok(internal_unauthorized());
    };
    let conn = schema(&state).await?;
    let body = if body.is_empty() {
        json!({})
    } else {
        body_json(&body)
    };
    let (event, tags) = event_default_from_body(&conn, id, &body)?;
    let event =
        event_get_event(&conn, event["PlayerEventId"].as_i64().unwrap_or(0))?.unwrap_or(event);
    let build = caller_build(&state, &headers);
    ok(event_result_for(&event, &tags, &build))
}

async fn event_get_v2(
    State(state): State<AppState>,
    Path(event_id): Path<String>,
    headers: HeaderMap,
) -> ApiResult {
    let id: i64 = event_id.parse().unwrap_or(0);
    let conn = schema(&state).await?;
    let Some(ev) = event_get_event(&conn, id)? else {
        return Ok(StatusCode::NOT_FOUND.into_response());
    };
    let tags = event_tags(&conn, id)?;
    let build = caller_build(&state, &headers);
    ok(event_result_for(&ev, &tags, &build))
}

async fn event_get_v1(
    State(state): State<AppState>,
    Path(event_id): Path<String>,
    uri: Uri,
) -> ApiResult {
    let id: i64 = event_id.parse().unwrap_or(0);
    let conn = schema(&state).await?;
    let Some(ev) = event_get_event(&conn, id)? else {
        return Ok(StatusCode::NOT_FOUND.into_response());
    };
    let tags = event_tags(&conn, id)?;
    let include = query_get(uri.query(), "includeDetails")
        .map(|v| v.eq_ignore_ascii_case("true"))
        .unwrap_or(false);
    ok(event_record(&ev, &tags, include))
}

async fn event_update(
    State(state): State<AppState>,
    Path(event_id): Path<String>,
    headers: HeaderMap,
    body: Bytes,
) -> ApiResult {
    let Some(id) = optional_claims(&state, &headers).and_then(|c| c.account_id()) else {
        return Ok(internal_unauthorized());
    };
    let event_id: i64 = event_id.parse().unwrap_or(0);
    let conn = schema(&state).await?;
    let Some(existing) = event_get_event(&conn, event_id)? else {
        return Ok(StatusCode::NOT_FOUND.into_response());
    };
    if existing["CreatorPlayerId"].as_i64() != Some(id) {
        return Ok(StatusCode::FORBIDDEN.into_response());
    }
    let body = if body.is_empty() {
        json!({})
    } else {
        body_json(&body)
    };
    let (updated, tags_opt) = apply_event_update(&conn, existing, &body)?;
    let tags = match tags_opt {
        Some(t) => t,
        None => event_tags(&conn, event_id)?,
    };
    let build = caller_build(&state, &headers);
    ok(event_result_for(&updated, &tags, &build))
}

async fn event_delete(
    State(state): State<AppState>,
    Path(event_id): Path<String>,
    headers: HeaderMap,
) -> ApiResult {
    let Some(id) = optional_claims(&state, &headers).and_then(|c| c.account_id()) else {
        return Ok(internal_unauthorized());
    };
    let event_id: i64 = event_id.parse().unwrap_or(0);
    let conn = schema(&state).await?;
    let Some(existing) = event_get_event(&conn, event_id)? else {
        return Ok(StatusCode::NOT_FOUND.into_response());
    };
    if existing["CreatorPlayerId"].as_i64() != Some(id) {
        return Ok(StatusCode::FORBIDDEN.into_response());
    }
    conn.execute(
        "DELETE FROM player_events WHERE event_id = ?1",
        params![event_id],
    )?;
    conn.execute(
        "DELETE FROM player_event_attendees WHERE event_id = ?1",
        params![event_id],
    )?;
    conn.execute(
        "DELETE FROM api_event_tags WHERE event_id = ?1",
        params![event_id],
    )?;
    conn.execute(
        "DELETE FROM api_event_broadcast WHERE event_id = ?1",
        params![event_id],
    )?;
    ok(json!({ "PlayerEvent": null, "Result": 0, "TagModifyResult": null }))
}

async fn event_respond(
    State(state): State<AppState>,
    headers: HeaderMap,
    body: Bytes,
) -> ApiResult {
    let Some(id) = optional_claims(&state, &headers).and_then(|c| c.account_id()) else {
        return Ok(internal_unauthorized());
    };
    let obj = body_json(&body);
    let Some(obj) = obj.as_object() else {
        return Ok(StatusCode::BAD_REQUEST.into_response());
    };
    let Some(event_id) = json_i64(obj, &["PlayerEventId"]) else {
        return Ok(StatusCode::BAD_REQUEST.into_response());
    };
    let Some(typ) = json_i64(obj, &["Type"]).filter(|t| (0..=2).contains(t)) else {
        return Ok(StatusCode::BAD_REQUEST.into_response());
    };
    let conn = schema(&state).await?;
    let Some(ev) = event_get_event(&conn, event_id)? else {
        return Ok(StatusCode::NOT_FOUND.into_response());
    };
    insert_event_attendee(&conn, event_id, id, typ)?;
    refresh_attendee_count(&conn, event_id)?;
    let updated = event_get_event(&conn, event_id)?.unwrap_or(ev);
    let tags = event_tags(&conn, event_id)?;
    let build = caller_build(&state, &headers);
    ok(event_result_for(&updated, &tags, &build))
}

async fn event_responses(State(state): State<AppState>, Path(event_id): Path<String>) -> ApiResult {
    let event_id: i64 = event_id.parse().unwrap_or(0);
    let conn = schema(&state).await?;
    let mut stmt = conn.prepare(
        "SELECT rowid, event_id, account_id, data FROM player_event_attendees WHERE event_id = ?1 ORDER BY rowid ASC",
    )?;
    let rows = stmt.query_map(params![event_id], |row| {
        Ok((
            row.get::<_, i64>(0)?,
            row.get::<_, i64>(1)?,
            row.get::<_, i64>(2)?,
            row.get::<_, String>(3)?,
        ))
    })?;
    let mut out = Vec::new();
    for row in rows {
        let (rowid, eid, pid, data) = row?;
        let d: Value = serde_json::from_str(&data).unwrap_or(json!({}));
        out.push(json!({
            "PlayerEventResponseId": rowid,
            "PlayerEventId": eid,
            "PlayerId": pid,
            "CreatedAt": d.get("CreatedAt").and_then(Value::as_str).unwrap_or(""),
            "Type": d.get("Type").and_then(Value::as_i64).unwrap_or(3),
        }));
    }
    ok(out)
}

async fn event_bulk_invite(
    State(state): State<AppState>,
    headers: HeaderMap,
    body: Bytes,
) -> ApiResult {
    let Some(id) = optional_claims(&state, &headers).and_then(|c| c.account_id()) else {
        return Ok(internal_unauthorized());
    };
    let obj = body_json(&body);
    let Some(obj) = obj.as_object() else {
        return Ok(StatusCode::BAD_REQUEST.into_response());
    };
    let Some(event_id) = json_i64(obj, &["PlayerEventId"]) else {
        return Ok(StatusCode::BAD_REQUEST.into_response());
    };
    let Some(invited) = obj.get("InvitedPlayerIds").and_then(Value::as_array) else {
        return Ok(StatusCode::BAD_REQUEST.into_response());
    };
    let conn = schema(&state).await?;
    let Some(existing) = event_get_event(&conn, event_id)? else {
        return Ok(StatusCode::NOT_FOUND.into_response());
    };
    let caller_on_event = existing["CreatorPlayerId"].as_i64() == Some(id)
        || conn
            .query_row(
                "SELECT EXISTS(SELECT 1 FROM player_event_attendees WHERE event_id = ?1 AND account_id = ?2)",
                params![event_id, id],
                |row| row.get::<_, bool>(0),
            )?;
    if !caller_on_event {
        return Ok(StatusCode::FORBIDDEN.into_response());
    }
    for value in invited {
        let Some(pid) = value.as_i64().filter(|p| *p > 0 && *p != id) else {
            continue;
        };
        let has: bool = conn.query_row(
            "SELECT EXISTS(SELECT 1 FROM player_event_attendees WHERE event_id = ?1 AND account_id = ?2)",
            params![event_id, pid],
            |row| row.get(0),
        )?;
        if !has {
            insert_event_attendee(&conn, event_id, pid, 3)?;
        }
    }
    let updated = event_get_event(&conn, event_id)?.unwrap_or(existing);
    let tags = event_tags(&conn, event_id)?;
    let build = caller_build(&state, &headers);
    ok(event_result_for(&updated, &tags, &build))
}

async fn event_broadcast(
    State(state): State<AppState>,
    headers: HeaderMap,
    body: Bytes,
) -> ApiResult {
    let Some(_id) = optional_claims(&state, &headers).and_then(|c| c.account_id()) else {
        return Ok(internal_unauthorized());
    };
    let obj = parse_any_object(&headers, &body);
    let Some(event_id) = json_i64(&obj, &["PlayerEventId", "playerEventId"]) else {
        return Ok(StatusCode::BAD_REQUEST.into_response());
    };
    let instance = json_i64(
        &obj,
        &["BroadcastRoomInstanceId", "broadcastRoomInstanceId"],
    );
    let conn = schema(&state).await?;
    let Some(mut ev) = event_get_event(&conn, event_id)? else {
        return Ok(StatusCode::NOT_FOUND.into_response());
    };
    if let Some(inst) = instance.filter(|i| *i > 0) {
        conn.execute(
            "INSERT INTO api_event_broadcast (event_id, room_instance_id) VALUES (?1, ?2)
             ON CONFLICT(event_id) DO UPDATE SET room_instance_id = excluded.room_instance_id",
            params![event_id, inst],
        )?;
    } else {
        conn.execute(
            "DELETE FROM api_event_broadcast WHERE event_id = ?1",
            params![event_id],
        )?;
    }
    ev = event_get_event(&conn, event_id)?.unwrap_or(ev);
    let tags = event_tags(&conn, event_id)?;
    let build = caller_build(&state, &headers);
    ok(event_result_for(&ev, &tags, &build))
}

async fn event_report(State(state): State<AppState>, headers: HeaderMap, body: Bytes) -> ApiResult {
    let Some(id) = optional_claims(&state, &headers).and_then(|c| c.account_id()) else {
        return Ok(internal_unauthorized());
    };
    let obj = body_json(&body);
    let Some(obj) = obj.as_object() else {
        return Ok(err_envelope(
            StatusCode::BAD_REQUEST,
            "PlayerEventId is required",
        ));
    };
    let Some(event_id) = json_i64(obj, &["PlayerEventId"]) else {
        return Ok(err_envelope(
            StatusCode::BAD_REQUEST,
            "PlayerEventId is required",
        ));
    };
    let conn = schema(&state).await?;
    if event_get_event(&conn, event_id)?.is_none() {
        return Ok(err_envelope(StatusCode::NOT_FOUND, "No such event"));
    }
    conn.execute(
        "INSERT INTO api_reports (data, created_at) VALUES (?1, ?2)",
        params![json!({ "kind": "event", "reporter": id, "eventId": event_id, "category": obj.get("ReportCategory"), "details": obj.get("Details") }).to_string(), now_iso()],
    )?;
    ok(json!({ "success": true, "error": "" }))
}

async fn event_edit_single(
    state: &AppState,
    headers: &HeaderMap,
    event_id: i64,
    edit: EventEdit,
) -> ApiResult {
    let Some(id) = optional_claims(state, headers).and_then(|c| c.account_id()) else {
        return Ok(internal_unauthorized());
    };
    let conn = schema(state).await?;
    let Some(existing) = event_get_event(&conn, event_id)? else {
        return Ok(StatusCode::NOT_FOUND.into_response());
    };
    if existing["CreatorPlayerId"].as_i64() != Some(id) {
        return Ok(StatusCode::FORBIDDEN.into_response());
    }
    let mut ev = existing.clone();
    let mut new_tags: Option<Vec<(String, i64)>> = None;
    match edit {
        EventEdit::Time { start, end } => {
            let obj = ev.as_object_mut().expect("object");
            if let Some(s) = start {
                let Some(s) = normalize_time(&s) else {
                    return Ok(StatusCode::BAD_REQUEST.into_response());
                };
                obj.insert("StartTime".into(), json!(s));
            }
            if let Some(e) = end {
                let Some(e) = normalize_time(&e) else {
                    return Ok(StatusCode::BAD_REQUEST.into_response());
                };
                obj.insert("EndTime".into(), json!(e));
            }
            let s = obj
                .get("StartTime")
                .and_then(Value::as_str)
                .unwrap_or("")
                .to_string();
            let e = obj
                .get("EndTime")
                .and_then(Value::as_str)
                .unwrap_or("")
                .to_string();
            if !validate_event_window(&s, &e) {
                return Ok(StatusCode::BAD_REQUEST.into_response());
            }
        }
        EventEdit::Accessibility(value) => {
            ev["Accessibility"] = json!(value);
        }
        EventEdit::Tags(tags) => {
            set_event_tags(&conn, event_id, &tags)?;
            new_tags = Some(tags);
        }
        EventEdit::Description(value) => {
            ev["Description"] = json!(value);
        }
        EventEdit::Name(value) => {
            let name = value.trim();
            if name.is_empty() || glyph_len(name) > MAX_EVENT_NAME_LENGTH {
                return Ok(StatusCode::BAD_REQUEST.into_response());
            }
            ev["Name"] = json!(name);
        }
        EventEdit::MultiInstance {
            is_multi,
            supports_chat,
            default_perms,
            request_perms,
        } => {
            if let Some(v) = is_multi {
                ev["IsMultiInstance"] = json!(v);
            }
            if let Some(v) = supports_chat {
                ev["SupportMultiInstanceRoomChat"] = json!(v);
            }
            if let Some(v) = default_perms {
                ev["DefaultBroadcastPermissions"] = json!(v);
            }
            if let Some(v) = request_perms {
                ev["CanRequestBroadcastPermissions"] = json!(v);
            }
        }
        EventEdit::Invalid => return Ok(StatusCode::BAD_REQUEST.into_response()),
    }
    save_event(&conn, &ev)?;
    let updated = event_get_event(&conn, event_id)?.unwrap_or(ev);
    let tags = match new_tags {
        Some(t) => t,
        None => event_tags(&conn, event_id)?,
    };
    let build = caller_build(state, headers);
    ok(event_result_for(&updated, &tags, &build))
}

enum EventEdit {
    Time {
        start: Option<String>,
        end: Option<String>,
    },
    Accessibility(i64),
    Tags(Vec<(String, i64)>),
    Description(String),
    Name(String),
    MultiInstance {
        is_multi: Option<bool>,
        supports_chat: Option<bool>,
        default_perms: Option<i64>,
        request_perms: Option<i64>,
    },
    Invalid,
}

fn parse_accessibility(raw: &str) -> Option<i64> {
    match raw.trim().to_ascii_lowercase().as_str() {
        "private" => Some(0),
        "public" => Some(1),
        "unlisted" => Some(2),
        "dev_only" => Some(3),
        "dev_unlisted" => Some(4),
        other => other.parse::<i64>().ok().filter(|n| (0..=4).contains(n)),
    }
}

fn parse_broadcast_permissions(raw: &str) -> Option<i64> {
    match raw.trim().to_ascii_lowercase().as_str() {
        "none" => Some(0),
        "roomowners" => Some(256),
        "all" => Some(2147483647),
        other => other
            .parse::<i64>()
            .ok()
            .filter(|n| [0, 256, 2147483647].contains(n)),
    }
}

fn parse_bool_field(raw: &str) -> Option<bool> {
    match raw.trim().to_ascii_lowercase().as_str() {
        "true" => Some(true),
        "false" => Some(false),
        _ => None,
    }
}

async fn event_time_edit(
    State(s): State<AppState>,
    Path(id): Path<String>,
    h: HeaderMap,
    b: Bytes,
) -> ApiResult {
    let fields = parse_body_fields(&h, &b)?;
    let start = if field(&fields, &["startTime"]).is_some() {
        field(&fields, &["startTime"]).map(str::to_string)
    } else {
        None
    };
    let end = if field(&fields, &["endTime"]).is_some() {
        field(&fields, &["endTime"]).map(str::to_string)
    } else {
        None
    };
    if start.is_none() && end.is_none() {
        return Ok(StatusCode::BAD_REQUEST.into_response());
    }
    event_edit_single(
        &s,
        &h,
        id.parse().unwrap_or(0),
        EventEdit::Time { start, end },
    )
    .await
}

async fn event_accessibility_edit(
    State(s): State<AppState>,
    Path(id): Path<String>,
    h: HeaderMap,
    b: Bytes,
) -> ApiResult {
    let fields = parse_body_fields(&h, &b)?;
    let Some(raw) = field(&fields, &["accessibility"]) else {
        return Ok(StatusCode::BAD_REQUEST.into_response());
    };
    let Some(value) = parse_accessibility(raw) else {
        return Ok(StatusCode::BAD_REQUEST.into_response());
    };
    event_edit_single(
        &s,
        &h,
        id.parse().unwrap_or(0),
        EventEdit::Accessibility(value),
    )
    .await
}

async fn event_tags_edit(
    State(s): State<AppState>,
    Path(id): Path<String>,
    h: HeaderMap,
    b: Bytes,
) -> ApiResult {
    let body = body_json(&b);
    let Some(tags) = parse_tags_input(&body) else {
        return Ok(StatusCode::BAD_REQUEST.into_response());
    };
    event_edit_single(&s, &h, id.parse().unwrap_or(0), EventEdit::Tags(tags)).await
}

async fn event_description_edit(
    State(s): State<AppState>,
    Path(id): Path<String>,
    h: HeaderMap,
    b: Bytes,
) -> ApiResult {
    let fields = parse_body_fields(&h, &b)?;
    let desc = field(&fields, &["description"]).unwrap_or("").to_string();
    if glyph_len(&desc) > MAX_EVENT_DESCRIPTION_LENGTH {
        return Ok(StatusCode::BAD_REQUEST.into_response());
    }
    event_edit_single(
        &s,
        &h,
        id.parse().unwrap_or(0),
        EventEdit::Description(desc),
    )
    .await
}

async fn event_name_edit(
    State(s): State<AppState>,
    Path(id): Path<String>,
    h: HeaderMap,
    b: Bytes,
) -> ApiResult {
    let fields = parse_body_fields(&h, &b)?;
    let Some(name) = field(&fields, &["name"]) else {
        return Ok(StatusCode::BAD_REQUEST.into_response());
    };
    event_edit_single(
        &s,
        &h,
        id.parse().unwrap_or(0),
        EventEdit::Name(name.to_string()),
    )
    .await
}

async fn event_multiinstance_edit(
    State(s): State<AppState>,
    Path(id): Path<String>,
    h: HeaderMap,
    b: Bytes,
) -> ApiResult {
    let fields = parse_body_fields(&h, &b)?;
    let is_multi = field(&fields, &["isMultiInstance"]).map(|v| parse_bool_field(v));
    let supports_chat =
        field(&fields, &["supportsMultiInstanceRoomChat"]).map(|v| parse_bool_field(v));
    let default_perms =
        field(&fields, &["defaultBroadcastPermissions"]).map(parse_broadcast_permissions);
    let request_perms =
        field(&fields, &["canRequestBroadcastPermissions"]).map(parse_broadcast_permissions);
    let invalid = is_multi == Some(None)
        || supports_chat == Some(None)
        || default_perms == Some(None)
        || request_perms == Some(None);
    let edit = if invalid {
        EventEdit::Invalid
    } else {
        EventEdit::MultiInstance {
            is_multi: is_multi.flatten(),
            supports_chat: supports_chat.flatten(),
            default_perms: default_perms.flatten(),
            request_perms: request_perms.flatten(),
        }
    };
    event_edit_single(&s, &h, id.parse().unwrap_or(0), edit).await
}

// ---------------------------------------------------------------------------
// Reputation, cheers, progression
// ---------------------------------------------------------------------------

fn default_reputation(id: i64) -> Value {
    json!({
        "AccountId": id,
        "IsCheerful": true,
        "Noteriety": 0,
        "SelectedCheer": 0,
        "CheerCredit": 20,
        "CheerGeneral": 0,
        "CheerHelpful": 0,
        "CheerCreative": 0,
        "CheerGreatHost": 0,
        "CheerSportsman": 0,
        "SubscriberCount": 0,
        "SubscribedCount": 0,
    })
}

fn load_reputation(conn: &Connection, id: i64) -> rusqlite::Result<Value> {
    let data: Option<String> = conn
        .query_row(
            "SELECT data FROM api_rep WHERE account_id = ?1",
            params![id],
            |row| row.get(0),
        )
        .optional()?;
    let mut value = data
        .and_then(|d| serde_json::from_str::<Value>(&d).ok())
        .filter(Value::is_object)
        .unwrap_or_else(|| default_reputation(id));
    if let Some(obj) = value.as_object_mut() {
        for (k, v) in default_reputation(id).as_object().unwrap() {
            obj.entry(k.clone()).or_insert_with(|| v.clone());
        }
        obj.insert("AccountId".into(), json!(id));
    }
    Ok(value)
}

fn save_reputation(conn: &Connection, id: i64, value: &Value) -> rusqlite::Result<()> {
    conn.execute(
        "INSERT INTO api_rep (account_id, data) VALUES (?1, ?2) ON CONFLICT(account_id) DO UPDATE SET data = excluded.data",
        params![id, value.to_string()],
    )?;
    Ok(())
}

async fn reputation_get(State(state): State<AppState>, Path(id): Path<String>) -> ApiResult {
    let id: i64 = id.parse().unwrap_or(0);
    let conn = schema(&state).await?;
    ok(load_reputation(&conn, id)?)
}

async fn reputation_bulk(
    State(state): State<AppState>,
    uri: Uri,
    headers: HeaderMap,
    body: Bytes,
) -> ApiResult {
    let mut raw = query_all(&uri, &["id", "accountId"]);
    if !body.is_empty() {
        let json_body = body_json(&body);
        if let Some(obj) = json_body.as_object() {
            for key in ["Ids", "ids", "id"] {
                match obj.get(key) {
                    Some(Value::Array(values)) => {
                        for v in values {
                            match v {
                                Value::Number(n) => {
                                    if let Some(i) = n.as_i64() {
                                        raw.push(i.to_string());
                                    }
                                }
                                Value::String(s) => raw.push(s.clone()),
                                _ => {}
                            }
                        }
                    }
                    Some(Value::String(s)) => raw.push(s.clone()),
                    Some(Value::Number(n)) => raw.push(n.to_string()),
                    _ => {}
                }
            }
        } else if let Ok(fields) = parse_body_fields(&headers, &body) {
            raw.extend(form_all(&fields, "id"));
            raw.extend(form_all(&fields, "ids"));
            raw.extend(form_all(&fields, "Ids"));
        }
    }
    let ids = parse_ids(&raw);
    let conn = schema(&state).await?;
    let mut out = Vec::new();
    for id in ids {
        out.push(load_reputation(&conn, id)?);
    }
    ok(out)
}

async fn cheer_create(State(state): State<AppState>, headers: HeaderMap, body: Bytes) -> ApiResult {
    let Some(from) = optional_claims(&state, &headers).and_then(|c| c.account_id()) else {
        return Ok(internal_unauthorized());
    };
    let fields = parse_body_fields(&headers, &body)?;
    let Some(to) = field(&fields, &["PlayerIdTo"]).and_then(|v| v.trim().parse::<i64>().ok())
    else {
        return ok(json!({ "Success": false, "Message": "PlayerIdTo is required" }));
    };
    if to == from {
        return ok(json!({ "Success": false, "Message": "You cannot cheer yourself" }));
    }
    let Some(category) = field(&fields, &["CheerCategory"])
        .and_then(|v| v.trim().parse::<i64>().ok())
        .filter(|c| (0..=4).contains(c))
    else {
        return ok(json!({ "Success": false, "Message": "CheerCategory is not a cheer category" }));
    };
    let conn = schema(&state).await?;
    let mut giver = load_reputation(&conn, from)?;
    let credit = giver["CheerCredit"].as_i64().unwrap_or(0);
    if credit <= 0 {
        return ok(json!({ "Success": false, "Message": "You are out of cheers for today" }));
    }
    giver["CheerCredit"] = json!(credit - 1);
    save_reputation(&conn, from, &giver)?;
    let mut target = load_reputation(&conn, to)?;
    let key = match category {
        0 => "CheerGeneral",
        1 => "CheerHelpful",
        2 => "CheerCreative",
        3 => "CheerGreatHost",
        _ => "CheerSportsman",
    };
    let old = target[key].as_i64().unwrap_or(0);
    target[key] = json!(old + 1);
    save_reputation(&conn, to, &target)?;
    ok(json!({ "Success": true, "Message": null }))
}

async fn set_selected_cheer(
    State(state): State<AppState>,
    headers: HeaderMap,
    body: Bytes,
) -> ApiResult {
    let Some(claims) = optional_claims(&state, &headers) else {
        return Ok(internal_unauthorized());
    };
    let Some(id) = claims.account_id() else {
        return Ok(internal_unauthorized());
    };
    let fields = parse_body_fields(&headers, &body)?;
    let Some(raw) = field(&fields, &["CheerCategory"]) else {
        return ok(json!({ "Success": false, "Message": "CheerCategory is required" }));
    };
    let value = raw.trim().parse::<i64>().unwrap_or(-1);
    let valid = (-1..=4).contains(&value) || (value == 9000 && claims.has_role("developer"));
    if !valid {
        return ok(json!({ "Success": false, "Message": "CheerCategory is not a cheer category" }));
    }
    let conn = schema(&state).await?;
    let mut rep = load_reputation(&conn, id)?;
    rep["SelectedCheer"] = json!(if value < 0 { 0 } else { value });
    save_reputation(&conn, id, &rep)?;
    ok(json!({ "Success": true, "Message": null }))
}

fn progression_json(id: i64, level: i64, xp: i64) -> Value {
    json!({ "PlayerId": id, "Level": level, "XP": xp })
}

async fn progression_get(State(state): State<AppState>, Path(id): Path<String>) -> ApiResult {
    let id: i64 = id.parse().unwrap_or(0);
    let conn = schema(&state).await?;
    let row: Option<(i64, i64)> = conn
        .query_row(
            "SELECT level, xp FROM api_progression WHERE account_id = ?1",
            params![id],
            |row| Ok((row.get(0)?, row.get(1)?)),
        )
        .optional()?;
    let (level, xp) = row.unwrap_or((1, 0));
    ok(progression_json(id, level, xp))
}

async fn progression_bulk(State(state): State<AppState>, uri: Uri) -> ApiResult {
    let ids = parse_ids(&query_all(&uri, &["id"]));
    let conn = schema(&state).await?;
    let mut out = Vec::new();
    for id in ids {
        let row: Option<(i64, i64)> = conn
            .query_row(
                "SELECT level, xp FROM api_progression WHERE account_id = ?1",
                params![id],
                |row| Ok((row.get(0)?, row.get(1)?)),
            )
            .optional()?;
        let (level, xp) = row.unwrap_or((1, 0));
        out.push(progression_json(id, level, xp));
    }
    ok(out)
}

async fn progression_bulk_post() -> ApiResult {
    ok(json!([]))
}

async fn xp_earned_today() -> ApiResult {
    ok(json!(0))
}

async fn progression_active() -> ApiResult {
    ok(json!(18))
}

async fn progression_event(Path(id): Path<String>) -> Response {
    let id: i64 = id.parse().unwrap_or(0);
    match progression_event_file(id) {
        Some(raw) => (
            [(header::CONTENT_TYPE, "application/json")],
            raw.to_string(),
        )
            .into_response(),
        None => StatusCode::NOT_FOUND.into_response(),
    }
}

async fn progression_record(
    State(state): State<AppState>,
    Path(id): Path<String>,
    headers: HeaderMap,
) -> ApiResult {
    let Some(account) = optional_claims(&state, &headers).and_then(|c| c.account_id()) else {
        return Ok(internal_unauthorized());
    };
    let event_id: i64 = id.parse().unwrap_or(0);
    ok(json!({
        "AccountId": account,
        "ProgressionEventId": event_id,
        "Xp": 0,
        "GameMinutesToday": 0,
        "RewardsCollected": 0,
        "BonusRewardsCollected": 0,
        "XpBoostLastPurchasedAt": null,
        "PremiumRewardsCollected": 0,
        "LimitedRewardCollectionState": 0,
    }))
}

async fn xp_boosts_activations() -> ApiResult {
    ok(json!({ "Results": [], "TotalResults": 0 }))
}

// ---------------------------------------------------------------------------
// Gameplay, gameplay-adjacent, rooms, inventory, account
// ---------------------------------------------------------------------------

async fn charades_words() -> ApiResult {
    let now = Utc::now();
    let april = now.month() == 4 && now.day() == 1;
    ok(if april {
        CHARADES_APRIL.clone()
    } else {
        CHARADES.clone()
    })
}

async fn keepsake_globalconfig() -> ApiResult {
    ok(
        json!({ "KeepsakeFeatureEnabled": true, "KeepsakeRoomLimit": 10, "SocialXpBoostEnabled": false }),
    )
}

async fn keepsake_room() -> ApiResult {
    Ok(StatusCode::NO_CONTENT.into_response())
}

async fn keepsake_categories() -> ApiResult {
    ok(json!({ "Results": [], "TotalResults": 0 }))
}

async fn community_board() -> ApiResult {
    ok(COMMUNITY_BOARD.clone())
}

async fn empty_list() -> ApiResult {
    ok(json!([]))
}

async fn empty_ok() -> ApiResult {
    Ok(StatusCode::OK.into_response())
}

async fn circuit_chip_list() -> ApiResult {
    ok(json!([]))
}

async fn sanitize_text(headers: HeaderMap, body: Bytes) -> ApiResult {
    let obj = parse_any_object(&headers, &body);
    let value = json_str(&obj, &["Value", "value"])
        .unwrap_or("")
        .to_string();
    let replacement = json_str(&obj, &["ReplacementChar", "replacementChar"])
        .and_then(|s| s.chars().next())
        .unwrap_or('*');
    let cleaned = censor_swears(&value, replacement);
    ok(json!(cleaned))
}

async fn sanitize_is_pure(
    State(state): State<AppState>,
    headers: HeaderMap,
    body: Bytes,
) -> ApiResult {
    if optional_claims(&state, &headers)
        .and_then(|c| c.account_id())
        .is_none()
    {
        return Ok(internal_unauthorized());
    }
    let obj = parse_any_object(&headers, &body);
    let value = json_str(&obj, &["Value", "value"]).unwrap_or("");
    ok(json!({ "IsPure": !contains_swears(value) }))
}

async fn sanitize_bulk(
    State(state): State<AppState>,
    headers: HeaderMap,
    body: Bytes,
) -> ApiResult {
    if optional_claims(&state, &headers)
        .and_then(|c| c.account_id())
        .is_none()
    {
        return Ok(StatusCode::UNAUTHORIZED.into_response());
    }
    let fields = parse_body_fields(&headers, &body);
    let values: Vec<String> = fields.map(|f| form_all(&f, "Values")).unwrap_or_default();
    let are_pure: Vec<bool> = values.iter().map(|v| !contains_swears(v)).collect();
    ok(json!({ "Success": true, "Error": null, "Value": { "ArePure": are_pure } }))
}

const PROFANITY: &[&str] = &[
    "shit", "fuck", "bitch", "asshole", "cunt", "dick", "bastard", "slut", "whore",
];

fn leet_normalize(input: &str) -> String {
    input
        .chars()
        .filter(|c| {
            !matches!(c, '\u{200B}' | '\u{200C}' | '\u{200D}' | '\u{FEFF}' | '\0')
                && !c.is_control()
        })
        .flat_map(|c| c.to_lowercase())
        .map(|c| match c {
            '1' | '!' => 'i',
            '0' => 'o',
            '3' => 'e',
            '4' | '@' => 'a',
            '5' | '$' => 's',
            '7' => 't',
            other => other,
        })
        .collect()
}

fn contains_swears(text: &str) -> bool {
    let normalized = leet_normalize(text);
    let words: Vec<&str> = normalized
        .split(|c: char| !c.is_alphanumeric())
        .filter(|w| !w.is_empty())
        .collect();
    let joined = words.join("");
    words.iter().any(|w| PROFANITY.iter().any(|p| w == p))
        || PROFANITY.iter().any(|p| p.len() >= 5 && joined.contains(p))
}

fn censor_swears(text: &str, replacement: char) -> String {
    let mut out = String::with_capacity(text.len());
    let mut word = String::new();
    let mut flush = |word: &mut String, out: &mut String| {
        if word.is_empty() {
            return;
        }
        let normalized = leet_normalize(word);
        if PROFANITY.iter().any(|p| normalized == *p)
            && normalized.chars().count() == word.chars().count()
        {
            for _ in word.chars() {
                out.push(replacement);
            }
        } else {
            out.push_str(word);
        }
        word.clear();
    };
    for c in text.chars() {
        if c.is_alphanumeric() || matches!(c, '!' | '@' | '$') {
            word.push(c);
        } else {
            flush(&mut word, &mut out);
            out.push(c);
        }
    }
    flush(&mut word, &mut out);
    out
}

async fn rooms_filters() -> ApiResult {
    ok(json!({
        "PinnedFilters": ["recroomoriginal", "featured", "new", "community", "rro"],
        "PopularFilters": ["recroomoriginal", "featured", "new", "community", "rro"],
        "TrendingFilters": null,
    }))
}

async fn verify_role(
    State(state): State<AppState>,
    headers: HeaderMap,
    uri: Uri,
    body: Bytes,
) -> ApiResult {
    let fields = parse_body_fields(&headers, &body).unwrap_or_default();
    let param = |name: &str| -> String {
        field(&fields, &[name])
            .map(str::to_string)
            .or_else(|| query_get(uri.query(), name))
            .unwrap_or_default()
    };
    let room_id: i64 = param("roomId").parse().unwrap_or(0);
    let role: i64 = param("role").parse().unwrap_or(0);
    let Some(account_id) = optional_claims(&state, &headers).and_then(|c| c.account_id()) else {
        return ok(json!(false));
    };
    if room_id == 0 {
        return ok(json!(false));
    }
    let conn = state.db.lock().await;
    let data: Option<String> = conn
        .query_row(
            "SELECT data FROM rooms WHERE room_id = ?1",
            params![room_id],
            |row| row.get(0),
        )
        .optional()?;
    let Some(room) = data.and_then(|d| serde_json::from_str::<Value>(&d).ok()) else {
        return ok(json!(false));
    };
    let creator = json_i64(
        room.as_object().unwrap_or(&Map::new()),
        &["CreatorAccountId", "CreatorPlayerId"],
    )
    .unwrap_or(0);
    if creator == account_id {
        return ok(json!(true));
    }
    let has_role = room
        .get("Roles")
        .and_then(Value::as_array)
        .map(|roles| {
            roles.iter().any(|r| {
                r.get("AccountId").and_then(Value::as_i64) == Some(account_id)
                    && r.get("Role").and_then(Value::as_i64).unwrap_or(-1) >= role
            })
        })
        .unwrap_or(false);
    ok(json!(has_role))
}

async fn room_report(State(state): State<AppState>, headers: HeaderMap, body: Bytes) -> ApiResult {
    let Some(reporter) = optional_claims(&state, &headers).and_then(|c| c.account_id()) else {
        return Ok(internal_unauthorized());
    };
    let fields = parse_body_fields(&headers, &body)?;
    let Some(room_id) = field(&fields, &["RoomId"]).and_then(|v| v.trim().parse::<i64>().ok())
    else {
        return Ok(err_envelope(StatusCode::BAD_REQUEST, "RoomId is required"));
    };
    let conn = schema(&state).await?;
    let exists: bool = conn.query_row(
        "SELECT EXISTS(SELECT 1 FROM rooms WHERE room_id = ?1)",
        params![room_id],
        |row| row.get(0),
    )?;
    if !exists {
        return Ok(err_envelope(StatusCode::NOT_FOUND, "No such room"));
    }
    conn.execute(
        "INSERT INTO api_reports (data, created_at) VALUES (?1, ?2)",
        params![json!({ "kind": "room", "reporter": reporter, "roomId": room_id, "category": field(&fields, &["ReportCategory"]), "details": field(&fields, &["Details"]) }).to_string(), now_iso()],
    )?;
    ok(json!({ "success": true, "error": "" }))
}

async fn quick_play(State(state): State<AppState>, headers: HeaderMap) -> ApiResult {
    if optional_claims(&state, &headers)
        .and_then(|c| c.account_id())
        .is_none()
    {
        return Ok(internal_unauthorized());
    }
    let conn = schema(&state).await?;
    let _ = conn; // quick play has no stored queue yet
    // One bare object, all null = nothing pending. An array throws Malformed Response.
    ok(json!({
        "TargetPlayerId": null,
        "RoomName": null,
        "ActionCode": null
    }))
}

// ---------------------------------------------------------------------------
// Moderation
// ---------------------------------------------------------------------------

async fn vote_to_kick_reasons() -> ApiResult {
    ok(json!([
        { "Reason": "Discriminatory language", "ReportCategory": 102 },
        { "Reason": "Discriminatory behavior", "ReportCategory": 102 },
        { "Reason": "Threats or encouraging suicide", "ReportCategory": 102 },
        { "Reason": "Toxic behavior", "ReportCategory": 102 },
        { "Reason": "Sexual behavior in public", "ReportCategory": 101 },
        { "Reason": "Sexual language in public", "ReportCategory": 101 },
        { "Reason": "Non-consensual sexual behavior", "ReportCategory": 101 },
        { "Reason": "Player in walls or floor", "ReportCategory": 103 },
        { "Reason": "Friendly fire", "ReportCategory": 103 },
        { "Reason": "Microphone spam", "ReportCategory": 103 },
        { "Reason": "Abusing bugs or exploits", "ReportCategory": 103 },
        { "Reason": "Spawn camping", "ReportCategory": 103 },
        { "Reason": "Inactive in games (AFK)", "ReportCategory": 6 },
        { "Reason": "Prefab swapping", "ReportCategory": 6 },
        { "Reason": "Not following game rules", "ReportCategory": 6 }
    ]))
}

async fn moderation_block_details() -> ApiResult {
    // Upstream "not blocked" shape. The newer client sends POST with no body, and its
    // decoder expects these PascalCase keys (ReportCategory is -1 when not blocked).
    ok(json!({
        "ReportCategory": -1,
        "Duration": 0,
        "GameSessionId": 0,
        "IsHostKick": false,
        "Message": null,
        "PlayerIdReporter": null,
        "IsBan": false,
        "IsVoiceModAutoban": false,
        "IsDeviceBan": false,
        "IsWarning": false,
        "VoteKickReason": null,
        "TimeoutStartedAt": null,
        "AssociatedAccountUsername": null,
        "ShowCreatorCodeOfConduct": false,
        "TopMessageOverride": null,
        "BottomMessageOverride": null
    }))
}

async fn report_create(
    State(state): State<AppState>,
    headers: HeaderMap,
    body: Bytes,
) -> ApiResult {
    let Some(reporter) = optional_claims(&state, &headers).and_then(|c| c.account_id()) else {
        return Ok(internal_unauthorized());
    };
    let fields = parse_body_fields(&headers, &body)?;
    let Some(reported) =
        field(&fields, &["PlayerIdReported"]).and_then(|v| v.trim().parse::<i64>().ok())
    else {
        return Ok(err_envelope(
            StatusCode::BAD_REQUEST,
            "PlayerIdReported is required",
        ));
    };
    let conn = schema(&state).await?;
    conn.execute(
        "INSERT INTO api_reports (data, created_at) VALUES (?1, ?2)",
        params![json!({ "kind": "player", "reporter": reporter, "reported": reported, "category": field(&fields, &["ReportCategory"]), "details": field(&fields, &["Details"]) }).to_string(), now_iso()],
    )?;
    let report_id = conn.last_insert_rowid();
    ok(
        json!({ "success": true, "error": "", "value": { "ReportId": report_id, "PlayerIdReported": reported } }),
    )
}

async fn report_simple_ok() -> ApiResult {
    ok(json!({ "success": true, "error": "" }))
}

async fn hile_report() -> ApiResult {
    // Upstream answers this report sink with a bare JSON `false`.
    ok(json!(false))
}

async fn report_auth_ok(State(state): State<AppState>, headers: HeaderMap) -> ApiResult {
    if optional_claims(&state, &headers)
        .and_then(|c| c.account_id())
        .is_none()
    {
        return Ok(internal_unauthorized());
    }
    ok(json!({ "success": true, "error": "" }))
}

async fn warning_ok() -> ApiResult {
    ok(json!({ "success": true, "error": "", "value": {} }))
}

async fn device_id_report() -> ApiResult {
    ok(json!(""))
}

// ---------------------------------------------------------------------------
// Saved-image metadata
// ---------------------------------------------------------------------------

fn image_obj_list(conn: &Connection) -> rusqlite::Result<Vec<(i64, Value)>> {
    let mut stmt = conn.prepare("SELECT image_id, data FROM images ORDER BY image_id ASC")?;
    let rows = stmt.query_map([], |row| {
        Ok((row.get::<_, i64>(0)?, row.get::<_, String>(1)?))
    })?;
    let mut out = Vec::new();
    for row in rows {
        let (id, data) = row?;
        if let Ok(value) = serde_json::from_str::<Value>(&data) {
            if value.is_object() {
                out.push((id, value));
            }
        }
    }
    Ok(out)
}

fn image_field_i64(img: &Value, keys: &[&str]) -> Option<i64> {
    img.as_object().and_then(|o| json_i64(o, keys))
}

fn image_str<'a>(img: &'a Value, keys: &[&str]) -> Option<&'a str> {
    img.as_object().and_then(|o| json_str(o, keys))
}

fn image_id(img: &Value, row_id: i64) -> i64 {
    image_field_i64(img, &["Id", "SavedImageId"]).unwrap_or(row_id)
}

fn image_accessibility(img: &Value) -> i64 {
    image_field_i64(img, &["Accessibility"]).unwrap_or(1)
}

fn image_deleted(img: &Value) -> bool {
    json_bool(
        img.as_object().unwrap_or(&Map::new()),
        &["Deleted", "IsDeleted"],
    )
    .unwrap_or(false)
}

fn image_player_dto(id: i64, img: &Value) -> Value {
    let image_name = image_str(img, &["ImageName"]).unwrap_or("");
    json!({
        "SavedImageId": image_id(img, id),
        "ImageName": image_name,
        "PlayerId": image_field_i64(img, &["PlayerId"]).unwrap_or(0),
        "RoomId": img.get("RoomId").cloned().unwrap_or(Value::Null),
        "PlayerEventId": img.get("PlayerEventId").cloned().unwrap_or(Value::Null),
        "ClubId": img.get("ClubId").cloned().unwrap_or(Value::Null),
        "Description": image_str(img, &["Description"]).unwrap_or(""),
        "Accessibility": image_accessibility(img),
        "AccessibilityLocked": json_bool(img.as_object().unwrap_or(&Map::new()), &["AccessibilityLocked"]).unwrap_or(false),
        "SavedImageType": image_field_i64(img, &["Type", "SavedImageType"]).unwrap_or(0),
        "CreatedAt": image_str(img, &["CreatedAt"]).unwrap_or(""),
        "CheerCount": image_field_i64(img, &["CheerCount"]).unwrap_or(0),
        "CommentCount": image_field_i64(img, &["CommentCount"]).unwrap_or(0),
    })
}

fn find_image_by_name(conn: &Connection, name: &str) -> rusqlite::Result<Option<(i64, Value)>> {
    for (row_id, img) in image_obj_list(conn)? {
        if image_str(&img, &["ImageName"]) == Some(name) {
            return Ok(Some((row_id, img)));
        }
    }
    Ok(None)
}

fn find_image_by_id(conn: &Connection, id: i64) -> rusqlite::Result<Option<(i64, Value)>> {
    let data: Option<String> = conn
        .query_row(
            "SELECT data FROM images WHERE image_id = ?1",
            params![id],
            |row| row.get(0),
        )
        .optional()?;
    let Some(data) = data else { return Ok(None) };
    let value: Value = serde_json::from_str(&data).unwrap_or(Value::Null);
    let actual_id = image_id(&value, id);
    Ok(Some((actual_id, value)))
}

fn save_image(conn: &Connection, row_id: i64, img: &Value) -> rusqlite::Result<()> {
    conn.execute(
        "INSERT INTO images (image_id, data) VALUES (?1, ?2) ON CONFLICT(image_id) DO UPDATE SET data = excluded.data",
        params![row_id, img.to_string()],
    )?;
    Ok(())
}

async fn image_slideshow(State(state): State<AppState>, uri: Uri) -> ApiResult {
    let conn = schema(&state).await?;
    let take = query_get(uri.query(), "take")
        .and_then(|s| s.parse::<i64>().ok())
        .unwrap_or(10)
        .clamp(1, 100);
    let mut images: Vec<(i64, Value)> = image_obj_list(&conn)?
        .into_iter()
        .filter(|(_, img)| {
            !image_deleted(img)
                && image_accessibility(img) == 1
                && img.get("RoomId").and_then(Value::as_i64).is_some()
        })
        .collect();
    images.sort_by(|a, b| {
        let ca = image_field_i64(&a.1, &["CheerCount"]).unwrap_or(0);
        let cb = image_field_i64(&b.1, &["CheerCount"]).unwrap_or(0);
        cb.cmp(&ca).then_with(|| {
            image_str(&b.1, &["CreatedAt"])
                .unwrap_or("")
                .cmp(image_str(&a.1, &["CreatedAt"]).unwrap_or(""))
        })
    });
    let selected_images: Vec<(i64, Value)> = images.into_iter().take(take as usize).collect();
    drop(conn);
    let mut selected: Vec<Value> = Vec::new();
    for (id, img) in selected_images {
        let mut dto = image_player_dto(id, &img);
        if let (Some(player_id), Some(obj)) =
            (image_field_i64(&img, &["PlayerId"]), dto.as_object_mut())
        {
            if let Ok(Some(account)) = load_account(&state, player_id).await {
                obj.insert("Username".into(), json!(account.username));
            }
        }
        selected.push(dto);
    }
    let valid_till = (Utc::now() + Duration::minutes(5)).to_rfc3339_opts(SecondsFormat::Secs, true);
    ok(json!({ "Images": selected, "ValidTill": valid_till }))
}

async fn image_bulk(State(state): State<AppState>, uri: Uri) -> ApiResult {
    let ids = parse_ids(&query_all(&uri, &["ids", "id"]));
    let conn = schema(&state).await?;
    let mut out = Vec::new();
    for id in ids {
        if let Some((row_id, img)) = find_image_by_id(&conn, id)? {
            if !image_deleted(&img) && image_accessibility(&img) == 1 {
                out.push(image_player_dto(row_id, &img));
            }
        }
    }
    ok(out)
}

async fn image_by_id(
    State(state): State<AppState>,
    Path(id): Path<String>,
    headers: HeaderMap,
) -> ApiResult {
    let id: i64 = id.parse().unwrap_or(0);
    let conn = schema(&state).await?;
    let Some((_row_id, img)) = find_image_by_id(&conn, id)? else {
        return Ok(StatusCode::NOT_FOUND.into_response());
    };
    if image_deleted(&img) {
        return Ok(StatusCode::NOT_FOUND.into_response());
    }
    let caller = optional_claims(&state, &headers).and_then(|c| c.account_id());
    if image_accessibility(&img) == 0 && caller != image_field_i64(&img, &["PlayerId"]) {
        return Ok(StatusCode::NOT_FOUND.into_response());
    }
    ok(img)
}

async fn image_by_name(State(state): State<AppState>, headers: HeaderMap, uri: Uri) -> ApiResult {
    let Some(name) = query_get(uri.query(), "name") else {
        return Err(ApiError::bad_request("name is required"));
    };
    if name.is_empty() {
        return Err(ApiError::bad_request("name is required"));
    }
    let conn = schema(&state).await?;
    let Some((_row_id, img)) = find_image_by_name(&conn, &name)? else {
        return Ok(StatusCode::NOT_FOUND.into_response());
    };
    if image_deleted(&img) {
        return Ok(StatusCode::NOT_FOUND.into_response());
    }
    let caller = optional_claims(&state, &headers).and_then(|c| c.account_id());
    if image_accessibility(&img) == 0 && caller != image_field_i64(&img, &["PlayerId"]) {
        return Ok(StatusCode::NOT_FOUND.into_response());
    }
    ok(img)
}

fn image_feed_filter<'a>(
    images: &'a [(i64, Value)],
    player_id: i64,
    caller: Option<i64>,
) -> Vec<(i64, &'a Value)> {
    images
        .iter()
        .filter(|(_, img)| {
            !image_deleted(img)
                && image_field_i64(img, &["PlayerId"]) == Some(player_id)
                && (image_accessibility(img) == 1 || caller == Some(player_id))
        })
        .map(|(id, img)| (*id, img))
        .collect()
}

fn sort_images_newest(out: &mut Vec<(i64, &Value)>) {
    out.sort_by(|a, b| {
        image_str(b.1, &["CreatedAt"])
            .unwrap_or("")
            .cmp(image_str(a.1, &["CreatedAt"]).unwrap_or(""))
            .then_with(|| image_id(b.1, b.0).cmp(&image_id(a.1, a.0)))
    });
}

async fn images_player(
    State(state): State<AppState>,
    Path(player_id): Path<String>,
    headers: HeaderMap,
) -> ApiResult {
    let player_id: i64 = player_id.parse().unwrap_or(0);
    let caller = optional_claims(&state, &headers).and_then(|c| c.account_id());
    let conn = schema(&state).await?;
    let images = image_obj_list(&conn)?;
    let mut out = image_feed_filter(&images, player_id, caller);
    sort_images_newest(&mut out);
    ok(out
        .into_iter()
        .map(|(id, img)| image_player_dto(id, img))
        .collect::<Vec<_>>())
}

async fn images_room(
    State(state): State<AppState>,
    Path(room_id): Path<String>,
    uri: Uri,
) -> ApiResult {
    let room_id: i64 = room_id.parse().unwrap_or(0);
    let conn = schema(&state).await?;
    let images = image_obj_list(&conn)?;
    let sort = query_get(uri.query(), "sort").unwrap_or_else(|| "Newest".into());
    let skip = query_get(uri.query(), "skip")
        .and_then(|s| s.parse::<usize>().ok())
        .unwrap_or(0);
    let take = query_get(uri.query(), "take")
        .and_then(|s| s.parse::<i64>().ok())
        .unwrap_or(50)
        .clamp(1, 100);
    let mut out: Vec<(i64, &Value)> = images
        .iter()
        .filter(|(_, img)| {
            !image_deleted(img)
                && image_accessibility(img) == 1
                && image_field_i64(img, &["RoomId"]) == Some(room_id)
        })
        .map(|(id, img)| (*id, img))
        .collect();
    if sort.eq_ignore_ascii_case("Cheer") || sort.eq_ignore_ascii_case("Popular") {
        out.sort_by(|a, b| {
            image_field_i64(b.1, &["CheerCount"])
                .unwrap_or(0)
                .cmp(&image_field_i64(a.1, &["CheerCount"]).unwrap_or(0))
        });
    } else {
        sort_images_newest(&mut out);
    }
    ok(out
        .into_iter()
        .skip(skip)
        .take(take as usize)
        .map(|(id, img)| image_player_dto(id, img))
        .collect::<Vec<_>>())
}

fn sniff_image(bytes: &[u8]) -> Option<(&'static str, &'static str)> {
    if bytes.len() >= 8 && bytes[..8] == [0x89, b'P', b'N', b'G', 0x0D, 0x0A, 0x1A, 0x0A] {
        return Some(("png", "image/png"));
    }
    if bytes.len() >= 3 && bytes[0] == 0xFF && bytes[1] == 0xD8 && bytes[2] == 0xFF {
        return Some(("jpg", "image/jpeg"));
    }
    None
}

async fn image_upload_saved(
    State(state): State<AppState>,
    headers: HeaderMap,
    req: Request,
) -> ApiResult {
    let Some(player_id) = optional_claims(&state, &headers).and_then(|c| c.account_id()) else {
        return Ok(internal_unauthorized());
    };
    let mut multipart = match Multipart::from_request(req, &state).await {
        Ok(m) => m,
        Err(_) => return Err(ApiError::bad_request("No file found in request")),
    };
    let mut file_bytes: Option<Vec<u8>> = None;
    let mut meta: Value = json!({});
    while let Ok(Some(field)) = multipart.next_field().await {
        let name = field.name().unwrap_or("").to_string();
        match name.as_str() {
            "imgMeta" => {
                if let Ok(text) = field.text().await {
                    if let Ok(v) = serde_json::from_str::<Value>(&text) {
                        if v.is_object() {
                            meta = v;
                        }
                    }
                }
            }
            "image" | "file" => {
                if let Ok(bytes) = field.bytes().await {
                    file_bytes = Some(bytes.to_vec());
                }
            }
            _ => {}
        }
    }
    let Some(bytes) = file_bytes else {
        return Ok(err_envelope(
            StatusCode::BAD_REQUEST,
            "No file found in request",
        ));
    };
    if bytes.len() > 64 * 1024 * 1024 {
        return Ok(err_envelope(
            StatusCode::PAYLOAD_TOO_LARGE,
            "image exceeds the upload limit",
        ));
    }
    let Some((ext, content_type)) = sniff_image(&bytes) else {
        return Ok(err_envelope(
            StatusCode::BAD_REQUEST,
            "image is not a PNG or JPEG image",
        ));
    };
    let conn = schema(&state).await?;
    let hash = crate::auth::sha256_hex(&format!("{:x?}", &bytes));
    if image_obj_list(&conn)?
        .iter()
        .any(|(_, img)| image_str(img, &["Hash"]) == Some(hash.as_str()))
    {
        return Ok(err_envelope(
            StatusCode::CONFLICT,
            "This image has already been uploaded",
        ));
    }
    let meta_obj = meta.as_object().cloned().unwrap_or_default();
    let saved_type = json_i64(&meta_obj, &["savedImageType"]).unwrap_or(0);
    // Keep a claimed room only if the caller's live presence is in that room.
    let claimed_room = json_i64(&meta_obj, &["roomId"]);
    let presence_room: Option<i64> = conn
        .query_row(
            "SELECT json_extract(data, '$.roomInstance.roomId') FROM presence WHERE account_id = ?1 AND COALESCE(json_extract(data, '$.expiresAt'), 0) > ?2",
            params![player_id, now_secs()],
            |row| row.get(0),
        )
        .optional()?
        .flatten();
    let room_id = claimed_room.filter(|r| *r > 0 && Some(*r) == presence_room);
    let folder = match saved_type {
        1 => "room",
        2 => "club",
        3 => "event",
        4 => "profile",
        _ => "sharecamera",
    };
    let name = format!(
        "{}/{}/{}.{}",
        folder,
        Utc::now().format("%Y-%m-%d"),
        uuid::Uuid::new_v4(),
        ext
    );
    let next_id: i64 = conn.query_row(
        "SELECT COALESCE(MAX(image_id), 0) + 1 FROM images",
        [],
        |row| row.get(0),
    )?;
    let now = now_iso();
    let image = json!({
        "Id": next_id,
        "Type": saved_type,
        "ImageName": name,
        "PlayerId": player_id,
        "RoomId": room_id,
        "PlayerEventId": json_i64(&meta_obj, &["playerEventId"]).filter(|v| *v > 0),
        "ClubId": null,
        "Description": json_str(&meta_obj, &["description"]).unwrap_or(""),
        "Accessibility": json_i64(&meta_obj, &["accessibility"]).unwrap_or(1),
        "AccessibilityLocked": false,
        "TaggedPlayerIds": [],
        "CheerCount": 0,
        "CommentCount": 0,
        "CreatedAt": now,
        "Hash": hash,
        "Deleted": false,
    });
    save_image(&conn, next_id, &image)?;
    conn.execute(
        "INSERT INTO files (file_key, content_type, data, created_at) VALUES (?1, ?2, ?3, ?4)
         ON CONFLICT(file_key) DO UPDATE SET content_type = excluded.content_type, data = excluded.data",
        params![image_str(&image, &["ImageName"]).unwrap_or(""), content_type, bytes, now_secs()],
    )?;
    drop(conn);
    if saved_type == 4 {
        if let Some(mut account) = load_account(&state, player_id).await? {
            account.profile_image = name.clone();
            crate::auth::save_account(&state, &account).await?;
        }
    }
    ok(json!({ "ImageName": name }))
}

async fn image_delete_saved(
    State(state): State<AppState>,
    headers: HeaderMap,
    body: Bytes,
) -> ApiResult {
    let Some(player_id) = optional_claims(&state, &headers).and_then(|c| c.account_id()) else {
        return Ok(internal_unauthorized());
    };
    let obj = parse_any_object(&headers, &body);
    let Some(name) = json_str(&obj, &["ImageName", "imageName"]) else {
        return Ok(err_envelope(
            StatusCode::BAD_REQUEST,
            "ImageName is required",
        ));
    };
    if name.is_empty() {
        return Ok(err_envelope(
            StatusCode::BAD_REQUEST,
            "ImageName is required",
        ));
    }
    let conn = schema(&state).await?;
    let Some((row_id, mut img)) = find_image_by_name(&conn, name)? else {
        return Ok(err_envelope(StatusCode::NOT_FOUND, "No such image"));
    };
    if image_field_i64(&img, &["PlayerId"]) != Some(player_id) {
        return Ok(err_envelope(StatusCode::FORBIDDEN, "Not your image"));
    }
    img["Deleted"] = json!(true);
    save_image(&conn, row_id, &img)?;
    conn.execute("DELETE FROM files WHERE file_key = ?1", params![name])?;
    ok(json!({ "success": true }))
}

async fn image_modify_accessibility(
    State(state): State<AppState>,
    headers: HeaderMap,
    body: Bytes,
) -> ApiResult {
    let Some(player_id) = optional_claims(&state, &headers).and_then(|c| c.account_id()) else {
        return Ok(internal_unauthorized());
    };
    let obj = parse_any_object(&headers, &body);
    let Some(name) = json_str(&obj, &["ImageName", "imageName"]) else {
        return Ok(err_envelope(
            StatusCode::BAD_REQUEST,
            "ImageName is required",
        ));
    };
    if name.is_empty() {
        return Ok(err_envelope(
            StatusCode::BAD_REQUEST,
            "ImageName is required",
        ));
    }
    let Some(access) =
        json_i64(&obj, &["Accessibility", "accessibility"]).filter(|v| *v == 0 || *v == 1)
    else {
        return Ok(err_envelope(
            StatusCode::BAD_REQUEST,
            "Accessibility must be 0 or 1",
        ));
    };
    let conn = schema(&state).await?;
    let Some((row_id, mut img)) = find_image_by_name(&conn, name)? else {
        return Ok(err_envelope(StatusCode::NOT_FOUND, "No such image"));
    };
    if image_field_i64(&img, &["PlayerId"]) != Some(player_id) {
        return Ok(err_envelope(StatusCode::FORBIDDEN, "Not your image"));
    }
    if json_bool(
        img.as_object().unwrap_or(&Map::new()),
        &["AccessibilityLocked"],
    )
    .unwrap_or(false)
    {
        return Ok(err_envelope(
            StatusCode::FORBIDDEN,
            "Accessibility is locked",
        ));
    }
    img["Accessibility"] = json!(access);
    save_image(&conn, row_id, &img)?;
    ok(json!({ "success": true }))
}

async fn image_modify_description(
    State(state): State<AppState>,
    headers: HeaderMap,
    body: Bytes,
) -> ApiResult {
    let Some(player_id) = optional_claims(&state, &headers).and_then(|c| c.account_id()) else {
        return Ok(internal_unauthorized());
    };
    let obj = parse_any_object(&headers, &body);
    let Some(name) = json_str(&obj, &["ImageName", "imageName"]) else {
        return Ok(err_envelope(
            StatusCode::BAD_REQUEST,
            "ImageName is required",
        ));
    };
    if name.is_empty() {
        return Ok(err_envelope(
            StatusCode::BAD_REQUEST,
            "ImageName is required",
        ));
    }
    let Some(description) = obj.get("Description").or_else(|| obj.get("description")) else {
        return Ok(err_envelope(
            StatusCode::BAD_REQUEST,
            "Description must be a string",
        ));
    };
    let Some(description) = description.as_str() else {
        return Ok(err_envelope(
            StatusCode::BAD_REQUEST,
            "Description must be a string",
        ));
    };
    let conn = schema(&state).await?;
    let Some((row_id, mut img)) = find_image_by_name(&conn, name)? else {
        return Ok(err_envelope(StatusCode::NOT_FOUND, "No such image"));
    };
    if image_field_i64(&img, &["PlayerId"]) != Some(player_id) {
        return Ok(err_envelope(StatusCode::FORBIDDEN, "Not your image"));
    }
    img["Description"] = json!(description);
    save_image(&conn, row_id, &img)?;
    ok(json!({ "success": true }))
}

async fn image_cheer(State(state): State<AppState>, headers: HeaderMap, body: Bytes) -> ApiResult {
    let Some(account_id) = optional_claims(&state, &headers).and_then(|c| c.account_id()) else {
        return Ok(internal_unauthorized());
    };
    let obj = body_json(&body);
    let Some(obj) = obj.as_object() else {
        return Ok(StatusCode::BAD_REQUEST.into_response());
    };
    let Some(saved_id) = json_i64(obj, &["SavedImageId", "Id"]) else {
        return Ok(StatusCode::BAD_REQUEST.into_response());
    };
    let cheer = json_bool(obj, &["Cheer"]).unwrap_or(true);
    let conn = schema(&state).await?;
    let Some((row_id, mut img)) = find_image_by_id(&conn, saved_id)? else {
        return Ok(err_envelope(StatusCode::NOT_FOUND, "No such image"));
    };
    let count = image_field_i64(&img, &["CheerCount"]).unwrap_or(0);
    if cheer {
        let changed = conn.execute(
            "INSERT OR IGNORE INTO api_image_cheers (image_id, account_id) VALUES (?1, ?2)",
            params![saved_id, account_id],
        )?;
        if changed > 0 {
            img["CheerCount"] = json!(count + 1);
        }
    } else {
        let changed = conn.execute(
            "DELETE FROM api_image_cheers WHERE image_id = ?1 AND account_id = ?2",
            params![saved_id, account_id],
        )?;
        if changed > 0 {
            img["CheerCount"] = json!((count - 1).max(0));
        }
    }
    save_image(&conn, row_id, &img)?;
    ok(json!({ "success": true }))
}

async fn image_cheered_lookup(
    State(state): State<AppState>,
    headers: HeaderMap,
    uri: Uri,
    body: Bytes,
) -> ApiResult {
    let Some(account_id) = optional_claims(&state, &headers).and_then(|c| c.account_id()) else {
        return Ok(internal_unauthorized());
    };
    let mut raw = query_all(&uri, &["id", "ids"]);
    if !body.is_empty() {
        if let Ok(fields) = parse_body_fields(&headers, &body) {
            raw.extend(form_all(&fields, "id"));
            raw.extend(form_all(&fields, "ids"));
        }
    }
    let ids = parse_ids(&raw);
    let conn = schema(&state).await?;
    let mut out = Vec::new();
    for id in ids {
        let cheered: bool = conn.query_row(
            "SELECT EXISTS(SELECT 1 FROM api_image_cheers WHERE image_id = ?1 AND account_id = ?2)",
            params![id, account_id],
            |row| row.get(0),
        )?;
        out.push(json!({ "SavedImageId": id, "IsCheered": cheered }));
    }
    ok(out)
}

async fn image_report(
    State(_state): State<AppState>,
    _headers: HeaderMap,
    Path(_id): Path<String>,
) -> ApiResult {
    ok(json!({ "success": true, "error": "" }))
}

// ---------------------------------------------------------------------------
// Photo tagging setting
// ---------------------------------------------------------------------------

async fn photo_tagging_get(State(state): State<AppState>, headers: HeaderMap) -> ApiResult {
    let Some(id) = optional_claims(&state, &headers).and_then(|c| c.account_id()) else {
        return Ok(internal_unauthorized());
    };
    let conn = schema(&state).await?;
    let value: Option<String> = conn
        .query_row(
            "SELECT value FROM player_settings WHERE account_id = ?1 AND key = 'playerPhotoTaggingSetting'",
            params![id],
            |row| row.get(0),
        )
        .optional()?;
    let setting: i64 = value.and_then(|v| v.trim().parse().ok()).unwrap_or(0);
    Ok(Json(json!(setting)).into_response())
}

async fn photo_tagging_put(
    State(state): State<AppState>,
    headers: HeaderMap,
    body: Bytes,
) -> ApiResult {
    let Some(id) = optional_claims(&state, &headers).and_then(|c| c.account_id()) else {
        return Ok(internal_unauthorized());
    };
    let obj = parse_any_object(&headers, &body);
    let posted = json_i64(&obj, &["Setting", "setting"]);
    let conn = schema(&state).await?;
    let mut setting: i64 = conn
        .query_row(
            "SELECT value FROM player_settings WHERE account_id = ?1 AND key = 'playerPhotoTaggingSetting'",
            params![id],
            |row| row.get::<_, String>(0),
        )
        .optional()?
        .and_then(|v| v.trim().parse().ok())
        .unwrap_or(0);
    if let Some(posted) = posted {
        setting = posted;
        conn.execute(
            "INSERT INTO player_settings (account_id, key, value) VALUES (?1, 'playerPhotoTaggingSetting', ?2)
             ON CONFLICT(account_id, key) DO UPDATE SET value = excluded.value",
            params![id, setting.to_string()],
        )?;
    }
    Ok(Json(json!(setting)).into_response())
}

// ---------------------------------------------------------------------------
// Small avatar / invention / outfit / inventory stubs
// ---------------------------------------------------------------------------

async fn auth_empty_list(State(state): State<AppState>, headers: HeaderMap) -> ApiResult {
    if optional_claims(&state, &headers)
        .and_then(|c| c.account_id())
        .is_none()
    {
        return Ok(internal_unauthorized());
    }
    ok(json!([]))
}

async fn auth_empty_ok(State(state): State<AppState>, headers: HeaderMap) -> ApiResult {
    if optional_claims(&state, &headers)
        .and_then(|c| c.account_id())
        .is_none()
    {
        return Ok(internal_unauthorized());
    }
    ok(json!({}))
}

fn empty_outfit_envelope() -> Value {
    json!({
        "FaceFeatures": "",
        "HairColor": "",
        "OutfitSelections": "",
        "SkinColor": ""
    })
}

async fn outfits_get(State(state): State<AppState>, headers: HeaderMap) -> ApiResult {
    let id = authed_id(&state, &headers).await?;
    let conn = state.db.lock().await;
    ensure_schema(&conn)?;
    let row: Option<String> = conn
        .query_row(
            "SELECT avatar FROM outfit WHERE account_id = ?1 AND set_id = 0",
            params![id],
            |row| row.get(0),
        )
        .optional()?;
    let outfit = row
        .and_then(|d| serde_json::from_str::<Value>(&d).ok())
        .unwrap_or_else(empty_outfit_envelope);
    ok(outfit)
}

async fn outfits_put(State(state): State<AppState>, headers: HeaderMap, body: Bytes) -> ApiResult {
    let id = authed_id(&state, &headers).await?;
    let mut value: Value = match serde_json::from_slice(&body) {
        Ok(value) => value,
        Err(_) => {
            return Ok((
                StatusCode::BAD_REQUEST,
                Json(json!({ "error": "Invalid request body" })),
            )
                .into_response());
        }
    };
    let Some(obj) = value.as_object_mut() else {
        return Ok((
            StatusCode::BAD_REQUEST,
            Json(json!({ "error": "Invalid request body" })),
        )
            .into_response());
    };
    let slot = obj.get("Slot").and_then(Value::as_i64).unwrap_or(0);
    obj.insert("Slot".into(), json!(slot));
    let conn = state.db.lock().await;
    ensure_schema(&conn)?;
    conn.execute(
        "INSERT INTO outfit (account_id, set_id, avatar) VALUES (?1, ?2, ?3)
         ON CONFLICT(account_id, set_id) DO UPDATE SET avatar = excluded.avatar",
        params![id, slot, value.to_string()],
    )?;
    ok(json!({ "Success": true, "Error": null, "error_id": null }))
}

async fn outfits_bulk(State(state): State<AppState>, headers: HeaderMap, body: Bytes) -> ApiResult {
    let _ = authed_id(&state, &headers).await?;
    let value: Value = match serde_json::from_slice(&body) {
        Ok(value) => value,
        Err(_) => {
            return Ok((
                StatusCode::BAD_REQUEST,
                Json(json!({ "error": "Invalid request body" })),
            )
                .into_response());
        }
    };
    let Some(obj) = value.as_object() else {
        return Ok((
            StatusCode::BAD_REQUEST,
            Json(json!({ "error": "Invalid request body" })),
        )
            .into_response());
    };
    let mut ids: Vec<i64> = Vec::new();
    if let Some(arr) = obj.get("AccountIds").and_then(Value::as_array) {
        for id in arr.iter().filter_map(Value::as_i64) {
            if !ids.contains(&id) {
                ids.push(id);
            }
        }
    }
    if ids.len() > 99 {
        return Ok((
            StatusCode::BAD_REQUEST,
            Json(json!({ "error": "At most 99 accounts per request" })),
        )
            .into_response());
    }
    let conn = state.db.lock().await;
    ensure_schema(&conn)?;
    let mut map = Map::new();
    for account_id in ids {
        let row: Option<String> = conn
            .query_row(
                "SELECT avatar FROM outfit WHERE account_id = ?1 AND set_id = 0",
                params![account_id],
                |row| row.get(0),
            )
            .optional()?;
        if let Some(outfit) = row.and_then(|d| serde_json::from_str::<Value>(&d).ok()) {
            map.insert(account_id.to_string(), outfit);
        }
    }
    ok(json!({ "OutfitsByAccountId": Value::Object(map) }))
}

async fn outfits_saved_get(State(state): State<AppState>, headers: HeaderMap) -> ApiResult {
    let id = authed_id(&state, &headers).await?;
    let conn = state.db.lock().await;
    ensure_schema(&conn)?;
    let mut stmt =
        conn.prepare("SELECT avatar FROM outfit WHERE account_id = ?1 ORDER BY set_id")?;
    let rows = stmt.query_map(params![id], |row| row.get::<_, String>(0))?;
    let mut out = Vec::new();
    for row in rows {
        if let Ok(v) = serde_json::from_str::<Value>(&row?) {
            out.push(v);
        }
    }
    ok(out)
}

async fn auth_empty_result_set(State(state): State<AppState>, headers: HeaderMap) -> ApiResult {
    if optional_claims(&state, &headers)
        .and_then(|c| c.account_id())
        .is_none()
    {
        return Ok(internal_unauthorized());
    }
    ok(json!({ "Results": [], "TotalResults": 0 }))
}

// ---------------------------------------------------------------------------
// Fallback
// ---------------------------------------------------------------------------

async fn fallback(method: Method, uri: Uri) -> Response {
    // Paths not ported still answer in a shape the client can usually consume. List
    // reads get an empty array, mutations get the common success envelope, and the
    // rest get an empty object.
    let path = uri.path().to_ascii_lowercase();
    let is_mutation = !matches!(method, Method::GET | Method::HEAD | Method::OPTIONS);
    if !is_mutation
        && (path.ends_with("/me") || path.contains("details") || path.contains("config"))
    {
        return Json(json!({})).into_response();
    }
    if is_mutation {
        return Json(json!({ "success": true })).into_response();
    }
    Json(json!([])).into_response()
}

// ---------------------------------------------------------------------------
// Router
// ---------------------------------------------------------------------------

// ---------------------------------------------------------------------------
// Inventions (saved locally so Inventor-made audio inventions show up in game and on the site)
// ---------------------------------------------------------------------------

fn base64_sha256(bytes: &[u8]) -> String {
    BASE64_STANDARD.encode(Sha256::digest(bytes))
}

fn invention_blob_hash(conn: &Connection, blob: &str) -> Option<String> {
    let blob = blob.trim().trim_start_matches('/');
    if blob.is_empty() {
        return None;
    }
    let key = format!("invention/{blob}");
    conn.query_row("SELECT data FROM files WHERE file_key = ?1", [key], |row| {
        row.get::<_, Vec<u8>>(0)
    })
    .optional()
    .ok()
    .flatten()
    .map(|data| base64_sha256(&data))
}

fn invention_version_from(conn: &Connection, inv: &Value, mut version: Value) -> Value {
    let Some(map) = version.as_object_mut() else {
        return json!({});
    };
    let replication = inv
        .get("ReplicationId")
        .cloned()
        .unwrap_or_else(|| json!(""));
    map.entry("ReplicationId".to_string())
        .or_insert(replication);
    let blob = map
        .get("BlobName")
        .and_then(Value::as_str)
        .unwrap_or("")
        .to_string();
    let hash = map
        .get("BlobHash")
        .and_then(Value::as_str)
        .map(str::to_string)
        .or_else(|| invention_blob_hash(conn, &blob));
    map.insert("BlobHash".into(), hash.map_or(Value::Null, |h| json!(h)));
    map.entry("HasBetaContent".to_string())
        .or_insert(json!(false));
    map.entry("UgcAccessibility".to_string())
        .or_insert(Value::Null);
    map.entry("ReferencedInventions".to_string())
        .or_insert_with(|| {
            inv.get("ReferencedInventions")
                .cloned()
                .unwrap_or(json!([]))
        });
    map.entry("ReferencedUnityAssetIds".to_string())
        .or_insert_with(|| {
            inv.get("ReferencedUnityAssetIds")
                .cloned()
                .unwrap_or(json!([]))
        });
    map.entry("CreatedAt".to_string())
        .or_insert_with(|| inv.get("CreatedAt").cloned().unwrap_or(json!("")));
    version
}
fn invention_version_bare(conn: &Connection, inv: &Value) -> Value {
    invention_version_from(
        conn,
        inv,
        inv.get("CurrentVersion")
            .cloned()
            .unwrap_or_else(|| json!({})),
    )
}
fn invention_past_versions(inv: &Value) -> Vec<Value> {
    inv.get("PastVersions")
        .and_then(Value::as_array)
        .cloned()
        .unwrap_or_default()
}
fn invention_version_number(conn: &Connection, inv: &Value, number: i64) -> Option<Value> {
    let current = inv
        .get("CurrentVersionNumber")
        .and_then(Value::as_i64)
        .unwrap_or(1);
    if number == 0 || number == current {
        return Some(invention_version_bare(conn, inv));
    }
    invention_past_versions(inv)
        .into_iter()
        .find(|v| v.get("VersionNumber").and_then(Value::as_i64) == Some(number))
        .map(|v| invention_version_from(conn, inv, v))
}
fn invention_fail(error: &str) -> Value {
    json!({ "Value": null, "Success": false, "Error": error, "error_id": null })
}
fn v9_error(status: StatusCode, error: &str) -> Response {
    (status, Json(invention_fail(error))).into_response()
}
fn json_i64_list(obj: &Map<String, Value>, keys: &[&str]) -> Option<Vec<i64>> {
    for key in keys {
        if let Some(Value::Array(items)) = obj.get(*key) {
            return Some(
                items
                    .iter()
                    .filter_map(|v| {
                        v.as_i64()
                            .or_else(|| v.as_str().and_then(|s| s.trim().parse::<i64>().ok()))
                    })
                    .collect(),
            );
        }
    }
    None
}
fn json_string_list(obj: &Map<String, Value>, keys: &[&str]) -> Option<Vec<String>> {
    for key in keys {
        if let Some(Value::Array(items)) = obj.get(*key) {
            return Some(
                items
                    .iter()
                    .filter_map(|v| v.as_str().map(str::to_string))
                    .collect(),
            );
        }
    }
    None
}
fn parse_tag_request(obj: &Map<String, Value>) -> Option<Vec<Value>> {
    let req = obj
        .get("tagsRequest")
        .or_else(|| obj.get("TagsRequest"))?
        .as_object()?;
    let mut out = Vec::new();
    for (key, typ) in [("AutoTags", 2), ("CustomTags", 0)] {
        if let Some(Value::Array(items)) = req.get(key) {
            for item in items {
                if let Some(tag) = item.as_str() {
                    let tag = tag.trim();
                    if !tag.is_empty() && tag.chars().count() <= 15 {
                        out.push(json!({ "Tag": tag, "Type": typ }));
                    }
                }
            }
        }
    }
    Some(out)
}

/// Add the flat fields the 2025 Maker Pen client reads from invention lists.
/// An invention that says UgcVersion 0 is hidden from that list.
fn invention_with_client_fields(conn: &Connection, inv: &Value) -> Value {
    let mut out = inv.clone();
    let version = invention_version_bare(conn, inv);
    let Some(map) = out.as_object_mut() else {
        return out;
    };
    let current = map
        .get("CurrentVersionNumber")
        .and_then(Value::as_i64)
        .unwrap_or(1);
    let ugc = map
        .get("UgcVersion")
        .and_then(Value::as_i64)
        .filter(|v| *v != 0)
        .unwrap_or(1);
    map.insert("UgcVersion".into(), json!(ugc));
    map.insert("LatestVersionNumber".into(), json!(current));
    map.entry("ForceCannotPublish".to_string())
        .or_insert(json!(false));
    map.entry("IsRecRoomApproved".to_string())
        .or_insert(json!(false));
    map.entry("DisplayMetadataJson".to_string())
        .or_insert(Value::Null);
    map.insert("CurrentVersion".into(), version);
    out
}

fn invention_envelope(conn: &Connection, inv: &Value, version: &Value) -> Value {
    let shown = invention_with_client_fields(conn, inv);
    json!({
        "Value": {
            "Status": 0,
            "Invention": shown,
            "InventionVersion": version,
            "TagsResponse": { "Result": 0, "Tags": [] }
        },
        "Success": true,
        "Error": null,
        "error_id": null
    })
}

fn load_invention(conn: &Connection, id: i64) -> Option<Value> {
    conn.query_row(
        "SELECT data FROM inventions WHERE invention_id = ?1",
        [id],
        |row| row.get::<_, String>(0),
    )
    .optional()
    .ok()
    .flatten()
    .and_then(|raw| serde_json::from_str::<Value>(&raw).ok())
}

fn save_invention(conn: &Connection, id: i64, creator: i64, data: &Value) -> rusqlite::Result<()> {
    conn.execute(
        "INSERT INTO inventions (invention_id, creator_id, data) VALUES (?1, ?2, ?3)
         ON CONFLICT(invention_id) DO UPDATE SET data = excluded.data",
        params![id, creator, data.to_string()],
    )?;
    Ok(())
}

async fn invention_save_v9(
    State(state): State<AppState>,
    headers: HeaderMap,
    body: Bytes,
) -> ApiResult {
    let Some(creator) = optional_claims(&state, &headers).and_then(|c| c.account_id()) else {
        return Ok(v9_error(StatusCode::UNAUTHORIZED, "Unauthorized"));
    };
    let b = body_json(&body);
    let Some(obj) = b.as_object() else {
        return ok(invention_fail("Invalid request body"));
    };
    let blob = json_str(obj, &["inventionDataFilename"])
        .unwrap_or("")
        .trim()
        .to_string();
    if blob.is_empty() {
        return ok(invention_fail("inventionDataFilename is required"));
    }
    let name = json_str(obj, &["name"])
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .unwrap_or("Untitled")
        .chars()
        .take(64)
        .collect::<String>();
    let description = json_str(obj, &["description"])
        .unwrap_or("")
        .chars()
        .take(512)
        .collect::<String>();
    let image_name = json_str(obj, &["imageName"]).unwrap_or("").to_string();
    let now = now_iso();
    let conn = schema(&state).await?;
    let id: i64 = conn.query_row(
        "SELECT COALESCE(MAX(invention_id), 100000) + 1 FROM inventions",
        [],
        |row| row.get(0),
    )?;
    let replication_id = uuid::Uuid::new_v4().to_string();
    let blob_hash = invention_blob_hash(&conn, &blob);
    let referenced_inventions = json_i64_list(obj, &["referencedInventions"]).unwrap_or_default();
    let referenced_assets = json_string_list(obj, &["referencedUnityAssetIds"]).unwrap_or_default();
    let tags = parse_tag_request(obj).unwrap_or_default();
    let version = json!({
        "InventionId": id,
        "ReplicationId": replication_id,
        "VersionNumber": 1,
        "InstantiationCost": json_i64(obj, &["instantiationCost"]).unwrap_or(0),
        "LightsCost": json_i64(obj, &["lightsCost"]).unwrap_or(0),
        "ChipsCost": json_i64(obj, &["chipsCost"]).unwrap_or(0),
        "CloudVariablesCost": json_i64(obj, &["cloudVariablesCost"]).unwrap_or(0),
        "AICost": json_i64(obj, &["aiCost"]).unwrap_or(0),
        "BlobName": blob,
        "BlobHash": blob_hash,
        "HasBetaContent": json_bool(obj, &["hasBetaContent"]).unwrap_or(false),
        "UgcAccessibility": null,
        "ReferencedInventions": referenced_inventions,
        "ReferencedUnityAssetIds": referenced_assets,
        "CreatedAt": now
    });
    let inv = json!({
        "InventionId": id,
        "ReplicationId": replication_id,
        "CreatorPlayerId": creator,
        "Name": name,
        "Description": description,
        "ImageName": image_name,
        "CurrentVersionNumber": 1,
        "LatestVersionNumber": 1,
        "UgcVersion": json_i64(obj, &["ugcVersion"]).filter(|v| *v != 0).unwrap_or(1),
        "ForceCannotPublish": false,
        "IsRecRoomApproved": false,
        "DisplayMetadataJson": json_str(obj, &["displayMetadataJson"]).map(|s| json!(s)).unwrap_or(Value::Null),
        "CurrentVersion": version.clone(),
        "Accessibility": 0,
        "IsPublished": false,
        "IsFeatured": false,
        "ModifiedAt": now,
        "CreatedAt": now,
        "FirstPublishedAt": null,
        "CreationRoomId": json_i64(obj, &["creationRoomId"]).unwrap_or(0),
        "NumPlayersHaveUsedInRoom": 0,
        "NumDownloads": 0,
        "CheerCount": 0,
        "CreatorPermission": 0,
        "GeneralPermission": 20,
        "IsAGInvention": false,
        "IsCertifiedInvention": false,
        "Price": 0,
        "AllowTrial": false,
        "HideFromPlayer": false,
        "ReferencedInventions": referenced_inventions,
        "ReferencedUnityAssetIds": referenced_assets,
        "Tags": tags
    });
    let mut inv = inv;
    if let Some(map) = inv.as_object_mut() {
        if let Some(v) = json_str(obj, &["longDescription"]) {
            map.insert(
                "LongDescription".into(),
                json!(v.chars().take(4096).collect::<String>()),
            );
        }
        if let Some(v) = json_i64(obj, &["convertedFromInventionId"]) {
            map.insert("ConvertedFromInventionId".into(), json!(v));
        }
    }
    save_invention(&conn, id, creator, &inv)?;
    ok(invention_envelope(&conn, &inv, &version))
}

async fn inventions_mine(State(state): State<AppState>, headers: HeaderMap) -> ApiResult {
    let Some(creator) = optional_claims(&state, &headers).and_then(|c| c.account_id()) else {
        return Ok(internal_unauthorized());
    };
    let conn = schema(&state).await?;
    let mut out = Vec::new();
    if let Ok(mut stmt) =
        conn.prepare("SELECT data FROM inventions WHERE creator_id = ?1 ORDER BY invention_id DESC")
    {
        if let Ok(rows) = stmt.query_map([creator], |row| row.get::<_, String>(0)) {
            for raw in rows.flatten() {
                if let Ok(v) = serde_json::from_str::<Value>(&raw) {
                    out.push(invention_with_client_fields(&conn, &v));
                }
            }
        }
    }
    ok(Value::Array(out))
}

fn invention_is_visible(inv: &Value, caller: Option<i64>, staff: bool) -> bool {
    if staff {
        return true;
    }
    if inv.get("IsPublished").and_then(Value::as_bool) == Some(true) {
        return true;
    }
    caller.is_some() && inv.get("CreatorPlayerId").and_then(Value::as_i64) == caller
}

fn caller_and_staff(state: &AppState, headers: &HeaderMap) -> (Option<i64>, bool) {
    match optional_claims(state, headers) {
        Some(c) => (c.account_id(), c.is_staff()),
        None => (None, false),
    }
}

fn parse_id_values(values: &[(String, String)]) -> Vec<i64> {
    let mut ids = Vec::new();
    for (k, v) in values {
        if k.eq_ignore_ascii_case("id") {
            for part in v.split(',') {
                if let Ok(id) = part.trim().parse::<i64>() {
                    ids.push(id);
                }
            }
        }
    }
    ids
}

fn invention_batch_value(
    conn: &Connection,
    ids: &[i64],
    caller: Option<i64>,
    staff: bool,
) -> Value {
    let mut out = Vec::new();
    for id in ids {
        if let Some(inv) = load_invention(conn, *id) {
            if invention_is_visible(&inv, caller, staff) {
                out.push(invention_with_client_fields(conn, &inv));
            }
        }
    }
    Value::Array(out)
}

async fn inventions_batch(
    State(state): State<AppState>,
    headers: HeaderMap,
    uri: Uri,
) -> ApiResult {
    let (caller, staff) = caller_and_staff(&state, &headers);
    let conn = schema(&state).await?;
    let ids = parse_id_values(&query_pairs(uri.query()));
    ok(invention_batch_value(&conn, &ids, caller, staff))
}

async fn inventions_batch_post(
    State(state): State<AppState>,
    headers: HeaderMap,
    body: Bytes,
) -> ApiResult {
    let (caller, staff) = caller_and_staff(&state, &headers);
    let mut ids = Vec::new();
    if let Ok(v) = serde_json::from_slice::<Value>(&body) {
        if let Some(obj) = v.as_object() {
            for key in ["id", "Id", "ids", "Ids"] {
                match obj.get(key) {
                    Some(Value::Array(items)) => {
                        for item in items {
                            if let Some(id) = item.as_i64().or_else(|| {
                                item.as_str().and_then(|s| s.trim().parse::<i64>().ok())
                            }) {
                                ids.push(id);
                            }
                        }
                    }
                    Some(Value::String(text)) => {
                        for part in text.split(',') {
                            if let Ok(id) = part.trim().parse::<i64>() {
                                ids.push(id);
                            }
                        }
                    }
                    Some(v) => {
                        if let Some(id) = v.as_i64() {
                            ids.push(id);
                        }
                    }
                    None => {}
                }
            }
        }
    } else {
        let fields = parse_body_fields(&headers, &body).unwrap_or_default();
        ids = parse_id_values(&fields);
    }
    let conn = schema(&state).await?;
    ok(invention_batch_value(&conn, &ids, caller, staff))
}

async fn invention_get(State(state): State<AppState>, uri: Uri) -> ApiResult {
    let id = query_pairs(uri.query())
        .into_iter()
        .find(|(k, _)| k == "inventionId")
        .and_then(|(_, v)| v.trim().parse::<i64>().ok());
    let Some(id) = id else {
        return Ok((
            StatusCode::BAD_REQUEST,
            Json(json!({ "error": "inventionId is required" })),
        )
            .into_response());
    };
    let conn = schema(&state).await?;
    match load_invention(&conn, id) {
        Some(inv) => ok(invention_with_client_fields(&conn, &inv)),
        None => Ok(StatusCode::NOT_FOUND.into_response()),
    }
}

async fn invention_version_get(State(state): State<AppState>, uri: Uri) -> ApiResult {
    let params = query_pairs(uri.query());
    let find = |key: &str| {
        params
            .iter()
            .find(|(k, _)| k.eq_ignore_ascii_case(key))
            .and_then(|(_, v)| v.trim().parse::<i64>().ok())
    };
    let Some(id) = find("inventionId") else {
        return Ok((
            StatusCode::BAD_REQUEST,
            Json(json!({ "error": "inventionId is required" })),
        )
            .into_response());
    };
    let Some(version) = find("version") else {
        return Ok((
            StatusCode::BAD_REQUEST,
            Json(json!({ "error": "version is required" })),
        )
            .into_response());
    };
    let conn = schema(&state).await?;
    let Some(inv) = load_invention(&conn, id) else {
        return Ok(StatusCode::NOT_FOUND.into_response());
    };
    match invention_version_number(&conn, &inv, version) {
        Some(v) => ok(v),
        None => Ok(StatusCode::NOT_FOUND.into_response()),
    }
}

async fn invention_versions_list(State(state): State<AppState>, uri: Uri) -> ApiResult {
    let id = query_pairs(uri.query())
        .into_iter()
        .find(|(k, _)| k.eq_ignore_ascii_case("inventionId"))
        .and_then(|(_, v)| v.trim().parse::<i64>().ok());
    let Some(id) = id else {
        return Ok((
            StatusCode::BAD_REQUEST,
            Json(json!({ "error": "inventionId is required" })),
        )
            .into_response());
    };
    let conn = schema(&state).await?;
    let Some(inv) = load_invention(&conn, id) else {
        return Ok(StatusCode::NOT_FOUND.into_response());
    };
    let mut list: Vec<Value> = invention_past_versions(&inv)
        .into_iter()
        .map(|v| invention_version_from(&conn, &inv, v))
        .collect();
    list.push(invention_version_bare(&conn, &inv));
    list.sort_by_key(|v| v.get("VersionNumber").and_then(Value::as_i64).unwrap_or(0));
    ok(Value::Array(list))
}

async fn invention_details(State(state): State<AppState>, uri: Uri) -> ApiResult {
    let id = query_pairs(uri.query())
        .into_iter()
        .find(|(k, _)| k.eq_ignore_ascii_case("inventionId"))
        .and_then(|(_, v)| v.trim().parse::<i64>().ok());
    let Some(id) = id else {
        return Ok((
            StatusCode::BAD_REQUEST,
            Json(json!({ "error": "inventionId is required" })),
        )
            .into_response());
    };
    let conn = schema(&state).await?;
    let Some(inv) = load_invention(&conn, id) else {
        return Ok(StatusCode::NOT_FOUND.into_response());
    };
    ok(json!({ "Tags": inv.get("Tags").cloned().unwrap_or_else(|| json!([])) }))
}

async fn invention_personal_details(
    State(state): State<AppState>,
    Path(_id): Path<i64>,
) -> ApiResult {
    let _ = schema(&state).await?;
    ok(json!({ "IsCheering": false }))
}

async fn invention_special_tags() -> ApiResult {
    ok(json!({ "AutoTags": [], "AGOnlyTags": [] }))
}

fn published_inventions(conn: &Connection) -> Vec<Value> {
    let mut out = Vec::new();
    if let Ok(mut stmt) = conn.prepare("SELECT data FROM inventions ORDER BY invention_id DESC") {
        if let Ok(rows) = stmt.query_map([], |row| row.get::<_, String>(0)) {
            for raw in rows.flatten() {
                if let Ok(v) = serde_json::from_str::<Value>(&raw) {
                    if v.get("IsPublished").and_then(Value::as_bool) == Some(true)
                        && v.get("HideFromPlayer").and_then(Value::as_bool) != Some(true)
                    {
                        out.push(v);
                    }
                }
            }
        }
    }
    out
}

async fn inventions_search(State(state): State<AppState>, uri: Uri) -> ApiResult {
    let params = query_pairs(uri.query());
    let get = |key: &str| {
        params
            .iter()
            .find(|(k, _)| k.eq_ignore_ascii_case(key))
            .map(|(_, v)| v.trim().to_string())
    };
    let value = get("value").unwrap_or_default();
    let skip = get("skip")
        .and_then(|v| v.parse::<usize>().ok())
        .unwrap_or(0);
    let take = get("take")
        .and_then(|v| v.parse::<usize>().ok())
        .unwrap_or(100);
    let conn = schema(&state).await?;
    let mut creator: Option<i64> = None;
    let mut text = value.as_str();
    if let Some(rest) = text.strip_prefix('@') {
        let mut parts = rest.splitn(2, char::is_whitespace);
        let username = parts.next().unwrap_or("");
        text = parts.next().unwrap_or("").trim();
        creator = conn.query_row(
            "SELECT account_id FROM accounts WHERE lower(json_extract(data, '$.username')) = lower(?1)",
            [username], |row| row.get::<_, i64>(0),
        ).optional().ok().flatten();
        if creator.is_none() {
            return ok(Value::Array(Vec::new()));
        }
    }
    let terms: Vec<String> = text.split_whitespace().map(|t| t.to_lowercase()).collect();
    let mut out: Vec<Value> = Vec::new();
    for inv in published_inventions(&conn) {
        if let Some(want) = creator {
            if inv.get("CreatorPlayerId").and_then(Value::as_i64) != Some(want) {
                continue;
            }
        }
        let hay = format!(
            "{} {}",
            inv.get("Name").and_then(Value::as_str).unwrap_or(""),
            inv.get("Description").and_then(Value::as_str).unwrap_or("")
        )
        .to_lowercase();
        if terms.iter().all(|t| hay.contains(t)) {
            out.push(invention_with_client_fields(&conn, &inv));
        }
    }
    ok(Value::Array(
        out.into_iter().skip(skip).take(take).collect(),
    ))
}

async fn inventions_from_creators(State(state): State<AppState>, uri: Uri) -> ApiResult {
    let params = query_pairs(uri.query());
    let creators = parse_id_values(&params);
    let get = |key: &str| {
        params
            .iter()
            .find(|(k, _)| k.eq_ignore_ascii_case(key))
            .and_then(|(_, v)| v.parse::<usize>().ok())
    };
    let skip = get("skip").unwrap_or(0);
    let take = get("take").unwrap_or(100);
    if creators.is_empty() {
        return ok(Value::Array(Vec::new()));
    }
    let conn = schema(&state).await?;
    let out: Vec<Value> = published_inventions(&conn)
        .into_iter()
        .filter(|inv| {
            inv.get("CreatorPlayerId")
                .and_then(Value::as_i64)
                .map(|id| creators.contains(&id))
                .unwrap_or(false)
        })
        .map(|inv| invention_with_client_fields(&conn, &inv))
        .collect();
    ok(Value::Array(
        out.into_iter().skip(skip).take(take).collect(),
    ))
}

async fn inventions_feed(State(state): State<AppState>) -> ApiResult {
    let conn = schema(&state).await?;
    let out: Vec<Value> = published_inventions(&conn)
        .into_iter()
        .take(50)
        .map(|inv| invention_with_client_fields(&conn, &inv))
        .collect();
    ok(Value::Array(out))
}

async fn invention_tag_filters(State(state): State<AppState>) -> ApiResult {
    let conn = schema(&state).await?;
    let mut counts: std::collections::HashMap<String, usize> = std::collections::HashMap::new();
    for inv in published_inventions(&conn) {
        if let Some(tags) = inv.get("Tags").and_then(Value::as_array) {
            for tag in tags {
                if let Some(name) = tag.get("Tag").and_then(Value::as_str) {
                    *counts.entry(name.to_string()).or_insert(0) += 1;
                }
            }
        }
    }
    let mut popular: Vec<(String, usize)> = counts.into_iter().collect();
    popular.sort_by(|a, b| b.1.cmp(&a.1).then_with(|| a.0.cmp(&b.0)));
    let popular: Vec<String> = popular.into_iter().take(20).map(|(t, _)| t).collect();
    let pinned: Vec<String> = popular.iter().take(5).cloned().collect();
    ok(json!({ "PinnedFilters": pinned, "PopularFilters": popular, "TrendingFilters": null }))
}

async fn invention_metadata(
    State(state): State<AppState>,
    headers: HeaderMap,
    body: Bytes,
) -> ApiResult {
    let Some(creator) = optional_claims(&state, &headers).and_then(|c| c.account_id()) else {
        return Ok(v9_error(StatusCode::UNAUTHORIZED, "Unauthorized"));
    };
    let b = body_json(&body);
    let Some(obj) = b.as_object() else {
        return ok(invention_fail("Invalid request body"));
    };
    let Some(id) = json_i64(obj, &["InventionId", "inventionId"]) else {
        return ok(invention_fail("InventionId is required"));
    };
    let conn = schema(&state).await?;
    let Some(mut inv) = load_invention(&conn, id) else {
        return ok(invention_fail("No such invention"));
    };
    if inv.get("CreatorPlayerId").and_then(Value::as_i64) != Some(creator) {
        return ok(invention_fail("Not your invention"));
    }
    let map = inv.as_object_mut().unwrap();
    if let Some(v) = json_str(obj, &["Name", "name"]) {
        map.insert("Name".into(), json!(v.chars().take(64).collect::<String>()));
    }
    if let Some(v) = json_str(obj, &["Description", "description"]) {
        map.insert(
            "Description".into(),
            json!(v.chars().take(512).collect::<String>()),
        );
    }
    if let Some(v) = json_str(obj, &["LongDescription", "longDescription"]) {
        map.insert(
            "LongDescription".into(),
            json!(v.chars().take(4096).collect::<String>()),
        );
    }
    if let Some(v) = json_str(obj, &["ImageName", "imageName"]) {
        map.insert("ImageName".into(), json!(v));
    }
    if let Some(tags) = parse_tag_request(obj) {
        map.insert("Tags".into(), Value::Array(tags));
    }
    map.insert("ModifiedAt".into(), json!(now_iso()));
    let version = invention_version_bare(&conn, &inv);
    save_invention(&conn, id, creator, &inv)?;
    ok(invention_envelope(&conn, &inv, &version))
}

async fn invention_publish(
    State(state): State<AppState>,
    headers: HeaderMap,
    body: Bytes,
) -> ApiResult {
    let Some(creator) = optional_claims(&state, &headers).and_then(|c| c.account_id()) else {
        return Ok(v9_error(StatusCode::UNAUTHORIZED, "Unauthorized"));
    };
    let b = body_json(&body);
    let Some(obj) = b.as_object() else {
        return ok(invention_fail("Invalid request body"));
    };
    let Some(id) = json_i64(obj, &["InventionId", "inventionId"]) else {
        return ok(invention_fail("InventionId is required"));
    };
    let conn = schema(&state).await?;
    let Some(mut inv) = load_invention(&conn, id) else {
        return ok(invention_fail("No such invention"));
    };
    if inv.get("CreatorPlayerId").and_then(Value::as_i64) != Some(creator) {
        return ok(invention_fail("Not your invention"));
    }
    let price_in = json_i64(obj, &["Price", "price"]);
    if let Some(price) = price_in {
        if price > 1000 {
            return ok(invention_fail("Price must be <= 1000"));
        }
    }
    let now = now_iso();
    let permission = json_i64(obj, &["Permission", "permission"]);
    let accessibility = json_i64(obj, &["Accessibility", "accessibility"]);
    let map = inv.as_object_mut().unwrap();
    map.insert("IsPublished".into(), json!(true));
    if let Some(p) = permission {
        map.insert("GeneralPermission".into(), json!(p));
    }
    if let Some(a) = accessibility {
        map.insert("Accessibility".into(), json!(a));
    }
    if let Some(p) = price_in.filter(|p| *p >= 0) {
        map.insert("Price".into(), json!(p));
    }
    map.insert("ModifiedAt".into(), json!(now));
    if map.get("FirstPublishedAt").map_or(true, Value::is_null) {
        map.insert("FirstPublishedAt".into(), json!(now));
    }
    let version = invention_version_bare(&conn, &inv);
    save_invention(&conn, id, creator, &inv)?;
    ok(invention_envelope(&conn, &inv, &version))
}

async fn invention_add_version(
    State(state): State<AppState>,
    headers: HeaderMap,
    body: Bytes,
) -> ApiResult {
    let Some(creator) = optional_claims(&state, &headers).and_then(|c| c.account_id()) else {
        return Ok(v9_error(StatusCode::UNAUTHORIZED, "Unauthorized"));
    };
    let b = body_json(&body);
    let Some(obj) = b.as_object() else {
        return ok(invention_fail("Invalid request body"));
    };
    let Some(id) = json_i64(obj, &["inventionId", "InventionId"]) else {
        return ok(invention_fail("InventionId is required"));
    };
    let blob = json_str(obj, &["inventionDataFilename"])
        .unwrap_or("")
        .trim()
        .to_string();
    if blob.is_empty() {
        return ok(invention_fail("inventionDataFilename is required"));
    }
    if blob.chars().count() > 256 {
        return ok(invention_fail(
            "inventionDataFilename must be at most 256 characters",
        ));
    }
    let conn = schema(&state).await?;
    let Some(mut inv) = load_invention(&conn, id) else {
        return ok(invention_fail("No such invention"));
    };
    if inv.get("CreatorPlayerId").and_then(Value::as_i64) != Some(creator) {
        return ok(invention_fail("Not your invention"));
    }
    let old_current = invention_version_bare(&conn, &inv);
    let old_number = old_current
        .get("VersionNumber")
        .and_then(Value::as_i64)
        .unwrap_or(1);
    let new_number = old_number + 1;
    let now = now_iso();
    let mut new_version = old_current.clone();
    if let Some(map) = new_version.as_object_mut() {
        map.insert("VersionNumber".into(), json!(new_number));
        map.insert("BlobName".into(), json!(blob));
        let hash = invention_blob_hash(&conn, &blob);
        map.insert("BlobHash".into(), hash.map_or(Value::Null, |h| json!(h)));
        map.insert("CreatedAt".into(), json!(now));
        for (field, keys) in [
            (
                "InstantiationCost",
                &["instantiationCost", "InstantiationCost"][..],
            ),
            ("LightsCost", &["lightsCost", "LightsCost"][..]),
            ("ChipsCost", &["chipsCost", "ChipsCost"][..]),
            (
                "CloudVariablesCost",
                &["cloudVariablesCost", "CloudVariablesCost"][..],
            ),
            ("AICost", &["aiCost", "AICost"][..]),
        ] {
            if let Some(v) = json_i64(obj, keys) {
                if v >= 0 {
                    map.insert(field.into(), json!(v));
                }
            }
        }
        if let Some(v) = json_bool(obj, &["hasBetaContent", "HasBetaContent"]) {
            map.insert("HasBetaContent".into(), json!(v));
        }
        if let Some(ids) = json_i64_list(obj, &["referencedInventions", "ReferencedInventions"]) {
            map.insert("ReferencedInventions".into(), json!(ids));
        }
        if let Some(ids) =
            json_string_list(obj, &["referencedUnityAssetIds", "ReferencedUnityAssetIds"])
        {
            map.insert("ReferencedUnityAssetIds".into(), json!(ids));
        }
    }
    let mut past = invention_past_versions(&inv);
    past.push(old_current);
    if past.len() > 99 {
        let drop = past.len() - 99;
        past.drain(0..drop);
    }
    if let Some(map) = inv.as_object_mut() {
        map.insert("PastVersions".into(), Value::Array(past));
        map.insert("CurrentVersionNumber".into(), json!(new_number));
        map.insert("LatestVersionNumber".into(), json!(new_number));
        map.insert("CurrentVersion".into(), new_version.clone());
        map.insert("ModifiedAt".into(), json!(now));
        if let Some(ids) = json_i64_list(obj, &["referencedInventions", "ReferencedInventions"]) {
            map.insert("ReferencedInventions".into(), json!(ids));
        }
        if let Some(ids) =
            json_string_list(obj, &["referencedUnityAssetIds", "ReferencedUnityAssetIds"])
        {
            map.insert("ReferencedUnityAssetIds".into(), json!(ids));
        }
        if let Some(tags) = parse_tag_request(obj) {
            map.insert("Tags".into(), Value::Array(tags));
        }
    }
    save_invention(&conn, id, creator, &inv)?;
    ok(invention_envelope(&conn, &inv, &new_version))
}

pub fn router() -> Router<AppState> {
    Router::new()
        // Config
        .route("/api/config/v1/amplitude", get(config_amplitude))
        .route("/api/config/v1/azurespeech", get(config_azurespeech))
        .route("/api/config/v1/backtrace", get(config_backtrace))
        .route("/api/config/v2", get(config_v2))
        .route("/api/versioncheck/v4", get(versioncheck))
        .route(
            "/api/versioncheck/islandedversions",
            get(versioncheck_islanded),
        )
        .route("/api/gameconfigs/v1/all", get(gameconfigs))
        .route("/statsigUserProperties", post(statsig_user_properties))
        .route("/voice/config", get(voice_config))
        // Account channels
        .route("/iam/me/channels/{type}", get(empty_list))
        // Relationships
        .route("/api/relationships/v2/get", get(relationships_get))
        .route(
            "/api/relationships/mutualfriends",
            get(relationships_mutual),
        )
        .route(
            "/api/relationships/v2/sendfriendrequest",
            get(relationship_send).post(relationship_send),
        )
        .route(
            "/api/relationships/v2/acceptfriendrequest",
            get(relationship_accept).post(relationship_accept),
        )
        .route(
            "/api/relationships/v2/removefriend",
            get(relationship_remove).post(relationship_remove),
        )
        .route(
            "/api/relationships/v2/addfriend",
            get(relationship_add).post(relationship_add),
        )
        .route(
            "/api/relationships/v1/ignore",
            get(relationship_ignore).post(relationship_ignore),
        )
        .route(
            "/api/relationships/v1/unignore",
            get(relationship_unignore).post(relationship_unignore),
        )
        .route(
            "/api/relationships/v1/mute",
            get(relationship_mute).post(relationship_mute),
        )
        .route(
            "/api/relationships/v1/unmute",
            get(relationship_unmute).post(relationship_unmute),
        )
        .route(
            "/api/relationships/v1/favorite",
            get(relationship_favorite).post(relationship_favorite),
        )
        .route(
            "/api/relationships/v1/unfavorite",
            get(relationship_unfavorite).post(relationship_unfavorite),
        )
        .route(
            "/api/relationships/v2/updateVoiceVolume",
            post(relationships_voice_volume),
        )
        // Messages
        .route("/api/messages/v2/send", post(message_send))
        .route("/api/messages/v1/sendMultiple", post(message_send_multiple))
        .route("/api/messages/v2/get", get(message_inbox))
        .route("/api/messages/v3/delete", post(message_delete))
        .route(
            "/api/messages/v1/friendOnlineStatus",
            post(friend_online_status),
        )
        .route(
            "/api/messages/v1/favoriteFriendOnlineStatus",
            get(favorite_friend_online_status),
        )
        // Player events
        .route("/api/playerevents/v1", get(events_feed))
        .route("/api/playerevents/v1/all", get(events_all))
        .route(
            "/api/playerevents/v1/all/{player_id}",
            get(events_all_player),
        )
        .route("/api/playerevents/v1/tagfilters", get(events_tagfilters))
        .route("/api/playerevents/v1/clubs", get(events_clubs))
        .route("/api/playerevents/v1/club/{club_id}", get(events_club))
        .route("/api/playerevents/v1/room/{room_id}", get(events_room))
        .route("/api/playerevents/v1/searchlive", get(events_searchlive))
        .route("/api/playerevents/v1/search", get(events_search))
        .route(
            "/api/playerevents/v1/bulk",
            get(events_bulk).post(events_bulk),
        )
        .route("/api/playerevents/v1/respond", post(event_respond))
        .route("/api/playerevents/v1/broadcast", post(event_broadcast))
        .route("/api/playerevents/v1/report", post(event_report))
        .route("/api/playerevents/v1/bulkInvite", post(event_bulk_invite))
        .route(
            "/api/playerevents/v1/{event_id}/responses",
            get(event_responses),
        )
        .route("/api/playerevents/v1/{event_id}", get(event_get_v1))
        .route("/api/playerevents/v2", post(event_create))
        .route(
            "/api/playerevents/v2/delete/{event_id}",
            post(event_delete).delete(event_delete),
        )
        .route("/api/playerevents/v2/{event_id}/time", put(event_time_edit))
        .route(
            "/api/playerevents/v2/{event_id}/accessibility",
            put(event_accessibility_edit),
        )
        .route("/api/playerevents/v2/{event_id}/tags", put(event_tags_edit))
        .route(
            "/api/playerevents/v2/{event_id}/description",
            put(event_description_edit),
        )
        .route("/api/playerevents/v2/{event_id}/name", put(event_name_edit))
        .route(
            "/api/playerevents/v2/{event_id}/multiinstance",
            put(event_multiinstance_edit),
        )
        .route(
            "/api/playerevents/v2/{event_id}",
            get(event_get_v2).post(event_update),
        )
        // Gameplay
        .route("/api/sanitize/v1", post(sanitize_text))
        .route("/api/sanitize/v1/isPure", post(sanitize_is_pure))
        .route("/api/sanitize/v2/isAllowed/bulk", post(sanitize_bulk))
        .route(
            "/api/activities/charades/v1/words/{activity}",
            get(charades_words),
        )
        .route("/api/keepsakes/globalconfig", get(keepsake_globalconfig))
        .route("/api/keepsakes/rooms/{room_id}", get(keepsake_room))
        .route("/api/keepsakes/categories", get(keepsake_categories))
        .route("/api/communityboard/v2/current", get(community_board))
        .route("/api/CircuitChipLists/{list}", get(circuit_chip_list))
        .route("/api/announcement/v1/get", get(empty_list))
        .route("/api/gamesight/event", post(empty_ok))
        // Moderation
        .route(
            "/api/PlayerReporting/v1/moderationBlockDetails",
            get(moderation_block_details).post(moderation_block_details),
        )
        .route(
            "/api/PlayerReporting/v1/voteToKickReasons",
            get(vote_to_kick_reasons),
        )
        .route("/api/PlayerReporting/v1/referee", post(report_simple_ok))
        .route("/api/referee/files", get(empty_list))
        .route("/api/PlayerReporting/v1/hile", post(hile_report))
        .route("/api/PlayerReporting/v3/create", post(report_create))
        .route("/api/PlayerReporting/v3/voteToKick", post(report_simple_ok))
        .route("/api/PlayerReporting/v1/instantKick", post(report_auth_ok))
        .route("/api/PlayerReporting/v1/roomModKick", post(report_auth_ok))
        .route("/api/PlayerReporting/v1/deviceId", post(device_id_report))
        .route("/api/chatreport/createChatReport", post(report_auth_ok))
        .route("/api/playerwarnings", post(warning_ok))
        // Rooms
        .route("/api/rooms/v1/filters", get(rooms_filters))
        .route("/api/rooms/v1/verifyRole", post(verify_role))
        .route("/api/rooms/v3/report", post(room_report))
        .route("/api/roomkeys/v1/mine", get(auth_empty_list))
        .route("/api/roomkeys/v1/room", get(empty_list))
        .route("/api/quickPlay/v1/getandclear", get(quick_play))
        // Reputation, cheers, progression
        .route("/api/playerReputation/v1/{id}", get(reputation_get))
        .route("/api/playerReputation/v1/bulk", post(reputation_bulk))
        .route(
            "/api/playerReputation/v2/bulk",
            get(reputation_bulk).post(reputation_bulk),
        )
        .route("/api/PlayerCheer/v1/create", post(cheer_create))
        .route(
            "/api/PlayerCheer/v1/SetSelectedCheer",
            post(set_selected_cheer),
        )
        .route(
            "/api/players/v1/progression/xpEarnedToday",
            get(xp_earned_today),
        )
        .route(
            "/api/players/v1/progression/bulk",
            post(progression_bulk_post),
        )
        .route(
            "/api/players/v2/progression/bulk",
            get(progression_bulk).post(progression_bulk_post),
        )
        .route("/api/v1/progression/bulk", post(progression_bulk_post))
        .route("/api/players/v1/progression/{id}", get(progression_get))
        .route("/api/progressionEvents/active", get(progression_active))
        .route("/api/progressionEvents/event/{id}", get(progression_event))
        .route(
            "/api/progressionEvents/record/{id}",
            get(progression_record),
        )
        .route(
            "/api/purchasableXpBoosts/activations",
            get(xp_boosts_activations),
        )
        // Saved images
        .route("/api/images/v1/slideshow", get(image_slideshow))
        .route("/api/images/v5/bulk", get(image_bulk))
        .route("/api/images/v6", get(image_by_name))
        .route("/api/images/v6/{id}", get(image_by_id))
        .route("/api/images/v4/room/{room_id}", get(images_room))
        .route("/api/images/v4/player/{player_id}", get(images_player))
        .route("/api/images/v5/player/{player_id}", get(images_player))
        .route("/api/images/v3/feed/player/{player_id}", get(images_player))
        .route("/api/images/v4/uploadsaved", post(image_upload_saved))
        .route("/api/images/v1/deletesaved", post(image_delete_saved))
        .route(
            "/api/images/v2/modifyaccessibility",
            post(image_modify_accessibility),
        )
        .route(
            "/api/images/v1/modifydescription",
            post(image_modify_description),
        )
        .route("/api/images/v1/cheer", post(image_cheer))
        .route(
            "/api/images/v5/cheered/bulk",
            get(image_cheered_lookup).post(image_cheered_lookup),
        )
        .route("/api/images/v2/named", get(empty_list))
        .route("/api/images/v1/{id}/report", post(image_report))
        .route(
            "/api/players/v1/playerPhotoTaggingSetting",
            get(photo_tagging_get).put(photo_tagging_put),
        )
        // Inventory / outfits / avatar / invention read stubs
        .route("/api/equipment/v2/getUnlocked", get(empty_list))
        .route("/api/consumables/v2/getUnlocked", get(auth_empty_list))
        .route("/outfits/me", get(outfits_get).put(outfits_put))
        .route("/outfits/bulk", post(outfits_bulk))
        .route("/outfits/me/saved", get(outfits_saved_get))
        .route("/api/inventions/v2/mine", get(inventions_mine))
        .route(
            "/api/inventions/v2/batch",
            get(inventions_batch).post(inventions_batch_post),
        )
        .route("/api/inventions/v2/search", get(inventions_search))
        .route("/api/inventions/v2/metadata", put(invention_metadata))
        .route("/api/inventions/v4/publish", post(invention_publish))
        .route("/api/inventions/v9/save", post(invention_save_v9))
        .route("/api/inventions/v8/addversion", post(invention_add_version))
        .route("/api/inventions/v1/toptoday", get(inventions_feed))
        .route("/api/inventions/v1/featured", get(inventions_feed))
        .route("/api/inventions/v1/featureddormskins", get(empty_list))
        .route(
            "/api/inventions/v1/fromcreators",
            get(inventions_from_creators),
        )
        .route("/api/inventions/v1", get(invention_get))
        .route("/api/inventions/v1/version", get(invention_version_get))
        .route("/api/inventions/v1/versions", get(invention_versions_list))
        .route("/api/inventions/v1/details", get(invention_details))
        .route(
            "/api/inventions/v1/personaldetails/{id}",
            get(invention_personal_details),
        )
        .route("/api/inventions/v1/tagfilters", get(invention_tag_filters))
        .route(
            "/api/inventions/v1/specialTags",
            get(invention_special_tags),
        )
        .merge(crate::services::avatar_items::router())
        .merge(crate::services::www::bff_router())
        .fallback(fallback)
}

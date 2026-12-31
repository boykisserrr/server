use axum::{
    Router,
    body::Bytes,
    extract::{Path, State},
    http::{HeaderMap, StatusCode, Uri, header},
    response::{IntoResponse, Response},
    routing::{delete, get, post, put},
};
use rusqlite::{Connection, OptionalExtension, params};
use serde_json::{Value, json};

use crate::{
    auth::{optional_claims, require_claims},
    error::{ApiError, ApiResult},
    state::AppState,
    util::{form_first, now_iso, now_secs, ok, parse_form_like, query_get, query_pairs, stable_id},
};

const CURATED_LISTS: &str = include_str!("../../assets/community/curated-lists.json");
const PLACEHOLDER_CREATED_AT: &str = "2026-08-24T18:44:52.438Z";
const DEFAULT_ROOM_IMAGE: &str = "DefaultRoomImage.jpg";

fn authed_id(state: &AppState, headers: &HeaderMap) -> Option<i64> {
    optional_claims(state, headers)?.account_id()
}

fn curated_static() -> Vec<Value> {
    serde_json::from_str(CURATED_LISTS).unwrap_or_default()
}

fn readable_list(list: &Value) -> Value {
    // Curated captures carry `ListId` as a string for precision; the client expects a number.
    let mut out = list.clone();
    if let Some(obj) = out.as_object_mut() {
        if let Some(id) = obj.get("ListId").cloned() {
            let numeric = match id {
                Value::Number(n) => n,
                Value::String(s) => serde_json::Number::from(s.parse::<i64>().unwrap_or(0)),
                _ => serde_json::Number::from(0),
            };
            obj.insert("ListId".into(), Value::Number(numeric));
        }
    }
    out
}

fn list_key(creator: i64, list_type: i64, name: &str) -> String {
    format!("{creator}:{list_type}:{}", name.to_lowercase())
}

fn load_player_lists(conn: &Connection) -> rusqlite::Result<Vec<Value>> {
    let mut stmt =
        conn.prepare("SELECT value FROM kv_store WHERE ns = 'player_lists' ORDER BY key ASC")?;
    let rows = stmt.query_map([], |row| row.get::<_, String>(0))?;
    let mut out = Vec::new();
    for row in rows {
        if let Ok(value) = serde_json::from_str::<Value>(&row?) {
            out.push(value);
        }
    }
    Ok(out)
}

fn find_owned_list(
    conn: &Connection,
    creator: i64,
    list_type: i64,
    name: &str,
) -> rusqlite::Result<Option<Value>> {
    let value: Option<String> = conn
        .query_row(
            "SELECT value FROM kv_store WHERE ns = 'player_lists' AND key = ?1",
            params![list_key(creator, list_type, name)],
            |row| row.get(0),
        )
        .optional()?;
    Ok(value.and_then(|v| serde_json::from_str(&v).ok()))
}

fn save_player_list(conn: &Connection, list: &Value) -> rusqlite::Result<()> {
    let creator = list
        .get("CreatorAccountId")
        .and_then(Value::as_i64)
        .unwrap_or(0);
    let list_type = list.get("Type").and_then(Value::as_i64).unwrap_or(0);
    let name = list.get("Name").and_then(Value::as_str).unwrap_or("");
    conn.execute(
        "INSERT INTO kv_store (ns, key, value) VALUES ('player_lists', ?1, ?2)
         ON CONFLICT(ns, key) DO UPDATE SET value = excluded.value",
        params![list_key(creator, list_type, name), list.to_string()],
    )?;
    Ok(())
}

fn next_list_id(conn: &Connection) -> rusqlite::Result<i64> {
    let lists = load_player_lists(conn)?;
    let max = lists
        .iter()
        .filter_map(|l| l.get("ListId").and_then(Value::as_i64))
        .max()
        .unwrap_or(0);
    Ok(max + 1)
}

fn reserved_name(name: &str) -> bool {
    name.starts_with("__SavedForLater") || name == "__SavedForLater"
}

fn placeholder_list(creator: i64, list_type: i64, name: &str, reserved: bool) -> Value {
    if reserved {
        json!({
            "ListId": 0,
            "CreatorAccountId": creator,
            "Name": name,
            "Description": Value::Null,
            "ImageName": DEFAULT_ROOM_IMAGE,
            "Type": list_type,
            "ItemIds": [],
            "Accessibility": 1,
            "CreatedAt": PLACEHOLDER_CREATED_AT,
        })
    } else {
        json!({
            "ListId": 1,
            "CreatorAccountId": creator,
            "Name": name,
            "Description": Value::Null,
            "ImageName": "DefaultListImage.jpg",
            "Type": list_type,
            "ItemIds": [],
            "Accessibility": 0,
            "CreatedAt": PLACEHOLDER_CREATED_AT,
        })
    }
}

fn saved_projection(list: &Value) -> Value {
    let mut value = list.clone();
    if let Some(obj) = value.as_object_mut() {
        obj.remove("Accessibility");
        if let Some(id) = obj.get("ListId").cloned() {
            let numeric = match id {
                Value::Number(n) => n,
                Value::String(s) => serde_json::Number::from(s.parse::<i64>().unwrap_or(0)),
                _ => serde_json::Number::from(0),
            };
            obj.insert("ListId".into(), Value::Number(numeric));
        }
    }
    value
}

fn write_envelope(list: &Value) -> Value {
    json!({
        "Value": saved_projection(list),
        "Success": true,
        "Error": Value::Null,
        "error_id": Value::Null,
    })
}

fn body_fields(headers: &HeaderMap, body: &Bytes) -> Vec<(String, String)> {
    parse_form_like(
        headers
            .get(header::CONTENT_TYPE)
            .and_then(|v| v.to_str().ok()),
        body,
    )
    .unwrap_or_default()
}

fn body_field(fields: &[(String, String)], name: &str) -> Option<String> {
    form_first(fields, name).or_else(|| {
        fields
            .iter()
            .find(|(k, _)| k.eq_ignore_ascii_case(name))
            .map(|(_, v)| v.clone())
    })
}

async fn health() -> Response {
    (
        [(header::CONTENT_TYPE, "text/plain; charset=utf-8")],
        "hello, world!",
    )
        .into_response()
}

async fn bulk(uri: Uri) -> ApiResult {
    let ids: Vec<String> = query_pairs(uri.query())
        .into_iter()
        .filter(|(k, _)| k.eq_ignore_ascii_case("id"))
        .map(|(_, v)| v)
        .collect();
    if ids.is_empty() {
        return ok(json!([]));
    }
    // Upstream serves one canned list for the bulk store lookup, regardless of the id.
    ok(json!([{
        "ListId": 17859340,
        "CreatorAccountId": 1,
        "Name": "My List",
        "Description": Value::Null,
        "ImageName": "",
        "Type": 1,
        "ItemIds": ["123", "456"],
        "CreatedAt": "2025-07-18T00:00:00Z",
    }]))
}

async fn read_curated(State(state): State<AppState>, uri: Uri) -> ApiResult {
    let creator_raw = query_get(uri.query(), "creatorAccountId");
    let creator: i64 = creator_raw
        .as_deref()
        .and_then(|v| v.parse().ok())
        .unwrap_or(0);
    let type_raw = query_get(uri.query(), "type");
    let list_type: i64 = type_raw
        .as_deref()
        .and_then(|v| v.parse().ok())
        .unwrap_or(0);
    let name = query_get(uri.query(), "name").unwrap_or_default();

    let conn = state.db.lock().await;
    if !name.is_empty() {
        if let Some(list) = find_owned_list(&conn, creator, list_type, &name)? {
            return ok(readable_list(&list));
        }
    }

    // Static captures: pick by name first, then by type for a page default.
    let captures = curated_static();
    let mut chosen: Option<&Value> = None;
    if !name.is_empty() {
        chosen = captures.iter().find(|l| {
            let lname = l.get("Name").and_then(Value::as_str).unwrap_or("");
            let name_ok = lname.eq_ignore_ascii_case(&name);
            let creator_ok =
                creator == 0 || l.get("CreatorAccountId").and_then(Value::as_i64) == Some(creator);
            let type_ok =
                list_type == 0 || l.get("Type").and_then(Value::as_i64) == Some(list_type);
            name_ok && creator_ok && type_ok
        });
        // A lower-cased bare name lookup (no creator/type) still resolves a capture.
        if chosen.is_none() && creator == 0 && list_type == 0 {
            chosen = captures.iter().find(|l| {
                l.get("Name")
                    .and_then(Value::as_str)
                    .unwrap_or("")
                    .eq_ignore_ascii_case(&name)
            });
        }
    } else if list_type != 0 {
        chosen = captures.iter().find(|l| {
            let type_ok = l.get("Type").and_then(Value::as_i64) == Some(list_type);
            let creator_ok =
                creator == 0 || l.get("CreatorAccountId").and_then(Value::as_i64) == Some(creator);
            type_ok && creator_ok
        });
    }
    if let Some(list) = chosen {
        let mut value = readable_list(list);
        if let Some(obj) = value.as_object_mut() {
            obj.entry("Accessibility").or_insert_with(|| json!(1));
        }
        return ok(value);
    }

    let placeholder = placeholder_list(creator, list_type, &name, reserved_name(&name));
    ok(placeholder)
}

async fn save_item(
    State(state): State<AppState>,
    Path((name, item_id)): Path<(String, String)>,
    headers: HeaderMap,
    uri: Uri,
    body: Bytes,
) -> ApiResult {
    let Some(caller) = authed_id(&state, &headers) else {
        return Err(ApiError::new(StatusCode::UNAUTHORIZED, ""));
    };
    let fields = body_fields(&headers, &body);
    let get_param = |key: &str, default: &str| -> String {
        body_field(&fields, key)
            .or_else(|| query_get(uri.query(), key))
            .filter(|v| !v.is_empty())
            .unwrap_or_else(|| default.to_string())
    };
    let list_type: i64 = get_param("type", "1").parse().unwrap_or(1);
    let accessibility: i64 = get_param("accessibility", "0").parse().unwrap_or(0);
    let conn = state.db.lock().await;
    let mut list = match find_owned_list(&conn, caller, list_type, &name)? {
        Some(existing) => existing,
        None => {
            let list_id = next_list_id(&conn)?;
            json!({
                "ListId": list_id,
                "CreatorAccountId": caller,
                "Name": name,
                "Description": Value::Null,
                "ImageName": if list_type == 1 { DEFAULT_ROOM_IMAGE } else { "DefaultListImage.jpg" },
                "Type": list_type,
                "ItemIds": [],
                "Accessibility": accessibility,
                "CreatedAt": now_iso(),
            })
        }
    };
    {
        let items = list
            .as_object_mut()
            .expect("list object")
            .entry("ItemIds")
            .or_insert_with(|| json!([]));
        if let Some(arr) = items.as_array_mut() {
            if !arr.iter().any(|v| v.as_str() == Some(item_id.as_str())) {
                arr.push(json!(item_id));
            }
        }
    }
    save_player_list(&conn, &list)?;
    ok(write_envelope(&list))
}

async fn remove_item(
    State(state): State<AppState>,
    Path((list_id, item_id)): Path<(String, String)>,
    headers: HeaderMap,
) -> ApiResult {
    let Some(caller) = authed_id(&state, &headers) else {
        return Err(ApiError::new(StatusCode::UNAUTHORIZED, ""));
    };
    let Ok(list_id) = list_id.parse::<i64>() else {
        return Err(ApiError::new(StatusCode::NOT_FOUND, ""));
    };
    let conn = state.db.lock().await;
    let lists = load_player_lists(&conn)?;
    let Some(mut list) = lists
        .into_iter()
        .find(|l| l.get("ListId").and_then(Value::as_i64) == Some(list_id))
    else {
        return Err(ApiError::new(StatusCode::NOT_FOUND, ""));
    };
    if list.get("CreatorAccountId").and_then(Value::as_i64) != Some(caller) {
        return Err(ApiError::new(StatusCode::FORBIDDEN, ""));
    }
    if let Some(arr) = list.get_mut("ItemIds").and_then(Value::as_array_mut) {
        arr.retain(|v| v.as_str() != Some(item_id.as_str()));
    }
    save_player_list(&conn, &list)?;
    ok(write_envelope(&list))
}

fn entity_list(ids: Vec<String>) -> Vec<Value> {
    ids.into_iter()
        .map(|id| json!({ "Id": id, "Context": Value::Null }))
        .collect()
}

fn personal_ids(
    conn: &Connection,
    caller: Option<i64>,
    key: &str,
) -> rusqlite::Result<Vec<String>> {
    let Some(caller) = caller else {
        return Ok(Vec::new());
    };
    match key {
        "savedforlater" | "savedforlater_rooms" | "savedforlater_playhighlight" => {
            Ok(find_owned_list(conn, caller, 1, "__SavedForLater_Rooms")?
                .and_then(|l| l.get("ItemIds").cloned())
                .and_then(|v| v.as_array().cloned())
                .map(|arr| {
                    arr.iter()
                        .filter_map(|v| v.as_str().map(str::to_string))
                        .collect()
                })
                .unwrap_or_default())
        }
        "favorites" | "favorites_playlibrary" => {
            let mut stmt = conn.prepare("SELECT room_id FROM room_interactions WHERE account_id = ?1 AND favorite = 1 ORDER BY updated_at DESC")?;
            let ids = stmt.query_map(params![caller], |row| row.get::<_, i64>(0))?;
            Ok(ids
                .filter_map(|r| r.ok())
                .map(|id| id.to_string())
                .collect())
        }
        "myrooms" | "my_rooms" | "rooms_myrooms_play" => {
            let mut stmt = conn.prepare("SELECT room_id FROM rooms WHERE json_extract(data, '$.creatorAccountId') = ?1 ORDER BY room_id ASC")?;
            let ids = stmt.query_map(params![caller], |row| row.get::<_, i64>(0))?;
            Ok(ids
                .filter_map(|r| r.ok())
                .map(|id| id.to_string())
                .collect())
        }
        "played"
        | "played_playlibrary"
        | "continueplaying"
        | "rooms_continueplaying_playlibrary" => {
            let mut stmt = conn.prepare("SELECT room_id FROM room_visits WHERE account_id = ?1 ORDER BY visited_at DESC LIMIT 50")?;
            let ids = stmt.query_map(params![caller], |row| row.get::<_, i64>(0))?;
            Ok(ids
                .filter_map(|r| r.ok())
                .map(|id| id.to_string())
                .collect())
        }
        _ => Ok(Vec::new()),
    }
}

async fn algorithmic(
    State(state): State<AppState>,
    Path(list): Path<String>,
    headers: HeaderMap,
    uri: Uri,
) -> ApiResult {
    let raw_type = query_get(uri.query(), "type").and_then(|v| v.parse::<i64>().ok());
    let echoed = raw_type.filter(|v| (0..=255).contains(v)).unwrap_or(1);
    let key = list.to_lowercase();
    let caller = authed_id(&state, &headers);
    let conn = state.db.lock().await;

    let ids: Vec<String> = if key == "staffpicks" {
        find_owned_list(&conn, 1, echoed, "staffpicks")?
            .or_else(|| {
                find_owned_list(&conn, 1, echoed, "StaffPicks")
                    .ok()
                    .flatten()
            })
            .and_then(|l| l.get("ItemIds").cloned())
            .and_then(|v| v.as_array().cloned())
            .map(|arr| {
                arr.iter()
                    .filter_map(|v| v.as_str().map(str::to_string))
                    .collect()
            })
            .unwrap_or_default()
    } else {
        personal_ids(&conn, caller, &key)?
    };
    ok(json!({ "Type": echoed, "Entities": entity_list(ids) }))
}

async fn contextual_features(State(state): State<AppState>, headers: HeaderMap) -> ApiResult {
    let _claims = require_claims(&state, &headers)?;
    ok(json!({ "success": true, "error_id": Value::Null, "error": Value::Null }))
}

async fn openapi() -> ApiResult {
    ok(json!({
        "openapi": "3.1.0",
        "info": { "title": "recflare lists (Rust)", "version": env!("CARGO_PKG_VERSION") },
        "paths": {
            "/": { "get": { "summary": "Health check" } },
            "/curatedlists/bulk": { "get": { "summary": "Canned bulk list lookup" } },
            "/curatedlists": { "get": { "summary": "One curated list" } },
            "/curatedlists/{name}/items/{itemId}/createlistifneeded": { "put": { "summary": "Save an item to a list" } },
            "/curatedlists/{listId}/items/{itemId}": { "delete": { "summary": "Remove an item from a list" } },
            "/algorithmiclists/{list}": { "get": { "summary": "One discovery row's entities" } },
            "/contextualfeatures": { "post": { "summary": "Accepted" } }
        }
    }))
}

pub fn router() -> Router<AppState> {
    Router::new()
        .route("/", get(health))
        .route("/curatedlists/bulk", get(bulk))
        .route("/curatedlists", get(read_curated))
        .route(
            "/curatedlists/{name}/items/{item_id}/createlistifneeded",
            put(save_item),
        )
        .route(
            "/curatedlists/{list_id}/items/{item_id}",
            delete(remove_item),
        )
        .route("/algorithmiclists/{list}", get(algorithmic))
        .route("/contextualfeatures", post(contextual_features))
        .route("/openapi.json", get(openapi))
}

#[allow(dead_code)]
fn _touch(_: i64) -> i64 {
    stable_id(&format!("{}", now_secs()))
}

//! Custom avatar items, Studio saves, direct bundle uploads, and ownership.

use std::collections::{HashMap, HashSet};

use axum::{
    Json, Router,
    body::to_bytes,
    extract::{FromRequest, Multipart, Path, Request, State},
    http::{HeaderMap, StatusCode, Uri, header},
    response::{IntoResponse, Response},
    routing::{get, post},
};
use base64::{Engine as _, engine::general_purpose::STANDARD};
use rusqlite::{Connection, OptionalExtension, params};
use serde_json::{Value, json};
use sha2::{Digest, Sha256};
use uuid::Uuid;

use crate::{
    auth::{TokenClaims, optional_claims, require_claims},
    services::cdn::{delete_file, ensure_media_tables, read_file, store_file},
    state::AppState,
    util::{now_iso, percent_decode, query_get, query_pairs},
};

const AVATAR_STUDIO_SLOTS: &[i64] = &[
    0, 2, 3, 10, 20, 100, 101, 102, 103, 104, 200, 203, 300, 301, 500, 501, 502, 503, 504, 505,
    506, 507, 508, 509, 510, 511, 512, 1000,
];
const MAX_PLAYER_ITEM_PRICE: i64 = 1000;
const MIN_PLAYER_ITEM_PRICE: i64 = 100;
const OUTFIT_TYPE_CUSTOM_SHIRT: i64 = 105;
const TOKENS_CURRENCY_TYPE: i64 = 2;
const COACH_ACCOUNT_ID: i64 = 1;
const BULK_CAP: usize = 100;
const MAX_FILE_BYTES: usize = 32 * 1024 * 1024;
const MAX_BUNDLE_BYTES: usize = 25 * 1024 * 1024;
const MAX_THUMBNAIL_BYTES: usize = 8 * 1024 * 1024;
const EMPTY_GUID: &str = "00000000-0000-0000-0000-000000000000";

struct UploadFile {
    filename: Option<String>,
    content_type: Option<String>,
    bytes: Vec<u8>,
}

struct SaveRow {
    id: i64,
    item_id: String,
    body_type: i64,
    unity_asset_id: String,
    source_filename: String,
    source_hash: String,
    thumbnail: String,
    moderation_image: Option<String>,
    configuration: String,
    description: Option<String>,
    update_current: i64,
    created_at: String,
}

fn resp(status: StatusCode, value: Value) -> Response {
    (status, Json(value)).into_response()
}

fn upper_ok(value: Value) -> Response {
    resp(
        StatusCode::OK,
        json!({
            "Value": value,
            "Success": true,
            "Error": null,
            "error_id": null,
            "value": value,
            "success": true,
            "error": null
        }),
    )
}

fn upper_fail(status: StatusCode, message: &str) -> Response {
    resp(
        status,
        json!({
            "Value": null,
            "Success": false,
            "Error": message,
            "error_id": null,
            "value": null,
            "success": false,
            "error": message
        }),
    )
}

fn low_ok(value: Value) -> Response {
    resp(
        StatusCode::OK,
        json!({ "success": true, "error": null, "value": value }),
    )
}

fn low_fail(status: StatusCode, message: &str) -> Response {
    resp(
        status,
        json!({ "success": false, "error": message, "value": null }),
    )
}

fn internal(message: impl Into<String>) -> Response {
    resp(
        StatusCode::INTERNAL_SERVER_ERROR,
        json!({ "error": message.into() }),
    )
}

fn sha256_bytes(bytes: &[u8]) -> [u8; 32] {
    let digest = Sha256::digest(bytes);
    let mut out = [0u8; 32];
    out.copy_from_slice(&digest);
    out
}

fn base64_sha256(bytes: &[u8]) -> String {
    STANDARD.encode(sha256_bytes(bytes))
}

fn sniff_image(bytes: &[u8]) -> Option<(&'static str, &'static str)> {
    if bytes.starts_with(&[0x89, b'P', b'N', b'G', 0x0d, 0x0a, 0x1a, 0x0a]) {
        Some(("png", "image/png"))
    } else if bytes.starts_with(&[0xff, 0xd8, 0xff]) {
        Some(("jpg", "image/jpeg"))
    } else {
        None
    }
}

fn safe_name(value: &str) -> bool {
    !value.is_empty()
        && value
            .chars()
            .all(|c| c.is_ascii_alphanumeric() || matches!(c, '_' | '.' | '/' | '-'))
        && !value
            .split('/')
            .any(|part| part.is_empty() || part == "." || part == "..")
}

fn valid_tags(value: &Value) -> bool {
    match value {
        Value::Null => true,
        Value::Array(tags) => {
            tags.len() <= 64
                && tags.iter().all(|tag| {
                    let Some(obj) = tag.as_object() else {
                        return false;
                    };
                    let tag_type = obj.get("TagType").and_then(Value::as_i64);
                    let text = obj.get("Value").and_then(Value::as_str);
                    tag_type.is_some_and(|t| (0..=255).contains(&t))
                        && text.is_some_and(|t| !t.is_empty() && t.len() <= 64)
                })
        }
        _ => false,
    }
}

fn valid_slot(slot: i64) -> bool {
    AVATAR_STUDIO_SLOTS.contains(&slot)
}

fn avatar_bit(outfit_type: i64) -> i64 {
    if outfit_type == 1000 {
        4
    } else if (500..=512).contains(&outfit_type) {
        2
    } else {
        1
    }
}

/// Ensure the local custom item, Studio save, Unity asset, ownership, and staff access tables.
pub(crate) fn ensure_schema_sync(conn: &Connection) -> rusqlite::Result<()> {
    ensure_media_tables(conn)?;
    conn.execute_batch(
        r#"
        CREATE TABLE IF NOT EXISTS custom_avatar_item (
            custom_avatar_item_id TEXT PRIMARY KEY,
            creator_account_id INTEGER NOT NULL,
            accessibility INTEGER NOT NULL DEFAULT 0,
            outfit_type INTEGER NOT NULL DEFAULT 105,
            created_at TEXT NOT NULL,
            data TEXT NOT NULL
        );
        CREATE INDEX IF NOT EXISTS idx_custom_avatar_item_creator
            ON custom_avatar_item(creator_account_id, created_at DESC);
        CREATE TABLE IF NOT EXISTS avatar_studio_save (
            id INTEGER PRIMARY KEY AUTOINCREMENT,
            item_id TEXT NOT NULL,
            body_type INTEGER NOT NULL,
            unity_asset_id TEXT NOT NULL,
            source_filename TEXT NOT NULL,
            source_hash TEXT NOT NULL,
            thumbnail TEXT NOT NULL,
            moderation_image TEXT,
            configuration TEXT NOT NULL,
            description TEXT,
            update_current INTEGER NOT NULL DEFAULT 0,
            created_at TEXT NOT NULL
        );
        CREATE INDEX IF NOT EXISTS idx_avatar_studio_save_item
            ON avatar_studio_save(item_id, id);
        CREATE TABLE IF NOT EXISTS unity_asset (
            unity_asset_id TEXT NOT NULL,
            target INTEGER NOT NULL,
            version INTEGER NOT NULL,
            kind TEXT NOT NULL,
            filename TEXT NOT NULL,
            hash TEXT NOT NULL
        );
        CREATE INDEX IF NOT EXISTS idx_unity_asset_id
            ON unity_asset(unity_asset_id, target);
        CREATE TABLE IF NOT EXISTS studio_avatar_build (
            cloud_build_id TEXT PRIMARY KEY,
            item_id TEXT NOT NULL,
            save_id INTEGER NOT NULL
        );
        CREATE TABLE IF NOT EXISTS inventory_custom (
            account_id INTEGER NOT NULL,
            custom_avatar_item_id TEXT NOT NULL,
            acquired_at TEXT NOT NULL,
            PRIMARY KEY (account_id, custom_avatar_item_id)
        );
        CREATE TABLE IF NOT EXISTS staff_studio_access (
            account_id INTEGER NOT NULL,
            kind TEXT NOT NULL,
            PRIMARY KEY (account_id, kind)
        );
        "#,
    )
}

async fn ensure_schema(state: &AppState) -> Result<(), Response> {
    let conn = state.db.lock().await;
    ensure_schema_sync(&conn).map_err(|e| internal(format!("database error: {e}")))
}

pub(crate) fn access_flags_sync(conn: &Connection, account_id: i64) -> i64 {
    let mut flags = 0i64;
    if let Ok(mut stmt) = conn.prepare("SELECT kind FROM staff_studio_access WHERE account_id = ?1")
    {
        if let Ok(rows) = stmt.query_map([account_id], |row| row.get::<_, String>(0)) {
            for kind in rows.flatten() {
                flags |= match kind.as_str() {
                    "avatar-items" => 1,
                    "avatar-costumes" => 2,
                    "avatar-badges" => 4,
                    "avatar-consumables" => 8,
                    _ => 0,
                };
            }
        }
    }
    flags
}

pub(crate) fn has_studio_grant_sync(conn: &Connection, account_id: i64) -> bool {
    conn.query_row(
        "SELECT EXISTS(SELECT 1 FROM staff_studio_access WHERE account_id = ?1 AND kind = 'studio')",
        [account_id],
        |row| row.get::<_, i64>(0),
    )
    .map(|v| v != 0)
    .unwrap_or(false)
}

fn is_item_admin(claims: &TokenClaims) -> bool {
    claims.has_role("admin") || claims.has_role("developer")
}

fn has_studio_access(conn: &Connection, claims: &TokenClaims, account_id: i64) -> bool {
    is_item_admin(claims)
        || claims.has_role("betastudio")
        || has_studio_grant_sync(conn, account_id)
}

fn avatar_allowed(
    conn: &Connection,
    claims: &TokenClaims,
    account_id: i64,
    outfit_type: i64,
) -> bool {
    if is_item_admin(claims) {
        return true;
    }
    (access_flags_sync(conn, account_id) & avatar_bit(outfit_type)) != 0
        && has_studio_access(conn, claims, account_id)
}

fn can_manage_room(conn: &Connection, claims: &TokenClaims, account_id: i64, room_id: i64) -> bool {
    if room_id <= 0 || is_item_admin(claims) {
        return true;
    }
    let raw: Option<String> = conn
        .query_row(
            "SELECT data FROM rooms WHERE room_id = ?1",
            [room_id],
            |row| row.get(0),
        )
        .optional()
        .ok()
        .flatten();
    let Some(raw) = raw else {
        return false;
    };
    let Ok(room) = serde_json::from_str::<Value>(&raw) else {
        return false;
    };
    let creator = room
        .get("creatorAccountId")
        .or_else(|| room.get("CreatorAccountId"))
        .and_then(Value::as_i64);
    creator == Some(account_id)
}

fn object_field_i64(obj: &serde_json::Map<String, Value>, keys: &[&str]) -> Option<i64> {
    keys.iter().find_map(|key| {
        obj.get(*key).and_then(|value| {
            value
                .as_i64()
                .or_else(|| value.as_str().and_then(|s| s.parse::<i64>().ok()))
        })
    })
}

fn normalize_item(mut item: Value) -> Value {
    if let Some(obj) = item.as_object_mut() {
        obj.entry("CurrentSaves").or_insert_with(|| json!([]));
        obj.entry("Tags").or_insert_with(|| json!([]));
        obj.entry("CustomBadgeMetadata").or_insert(Value::Null);
        obj.entry("RankingContext").or_insert(Value::Null);
        obj.entry("PurchaseInfo").or_insert(Value::Null);
        obj.entry("IsStudioAuthored")
            .or_insert_with(|| json!(false));
    }
    item
}

pub(crate) fn normalize_item_sync(item: Value) -> Value {
    normalize_item(item)
}

pub(crate) fn quest_item_sync(mut item: Value) -> Value {
    if let Some(saves) = item.get_mut("CurrentSaves").and_then(Value::as_array_mut) {
        for save in saves {
            if let Some(obj) = save.as_object_mut() {
                for key in ["UnityAsset", "UnityAsset2"] {
                    if let Some(name) = obj.get(key).and_then(Value::as_str) {
                        if !name.is_empty() && !name.starts_with("quest/") {
                            obj.insert(key.into(), json!(format!("quest/{name}")));
                        }
                    }
                }
            }
        }
    }
    item
}

fn get_item_sync(conn: &Connection, id: &str) -> rusqlite::Result<Option<Value>> {
    let raw: Option<String> = conn
        .query_row(
            "SELECT data FROM custom_avatar_item WHERE custom_avatar_item_id = ?1",
            [id],
            |row| row.get(0),
        )
        .optional()?;
    Ok(raw.and_then(|text| {
        serde_json::from_str::<Value>(&text)
            .ok()
            .map(normalize_item)
    }))
}

pub(crate) fn get_item_pub_sync(conn: &Connection, id: &str) -> Option<Value> {
    get_item_sync(conn, id).ok().flatten()
}

fn get_item_case_sync(conn: &Connection, id: &str) -> rusqlite::Result<Option<Value>> {
    if let Some(item) = get_item_sync(conn, id)? {
        return Ok(Some(item));
    }
    let lower: Option<String> = conn
        .query_row(
            "SELECT data FROM custom_avatar_item WHERE lower(custom_avatar_item_id) = lower(?1)",
            [id],
            |row| row.get(0),
        )
        .optional()?;
    Ok(lower.and_then(|text| {
        serde_json::from_str::<Value>(&text)
            .ok()
            .map(normalize_item)
    }))
}

fn item_id_of(item: &Value) -> String {
    item.get("CustomAvatarItemId")
        .and_then(Value::as_str)
        .unwrap_or("")
        .to_string()
}

fn insert_item_sync(conn: &Connection, item: &Value) -> rusqlite::Result<()> {
    let id = item_id_of(item);
    let creator = item
        .get("CreatorAccountId")
        .and_then(Value::as_i64)
        .unwrap_or(0);
    let accessibility = item
        .get("Accessibility")
        .and_then(Value::as_i64)
        .unwrap_or(0);
    let outfit = item
        .get("OutfitType")
        .and_then(Value::as_i64)
        .unwrap_or(OUTFIT_TYPE_CUSTOM_SHIRT);
    let created = item
        .get("CreatedAt")
        .and_then(Value::as_str)
        .unwrap_or("")
        .to_string();
    conn.execute(
        "INSERT INTO custom_avatar_item
         (custom_avatar_item_id, creator_account_id, accessibility, outfit_type, created_at, data)
         VALUES (?1, ?2, ?3, ?4, ?5, ?6)",
        params![
            id,
            creator,
            accessibility,
            outfit,
            created,
            item.to_string()
        ],
    )?;
    Ok(())
}

fn update_item_sync(conn: &Connection, item: &Value) -> rusqlite::Result<()> {
    let id = item_id_of(item);
    let accessibility = item
        .get("Accessibility")
        .and_then(Value::as_i64)
        .unwrap_or(0);
    let outfit = item
        .get("OutfitType")
        .and_then(Value::as_i64)
        .unwrap_or(OUTFIT_TYPE_CUSTOM_SHIRT);
    conn.execute(
        "UPDATE custom_avatar_item
         SET data = ?2, accessibility = ?3, outfit_type = ?4
         WHERE custom_avatar_item_id = ?1",
        params![id, item.to_string(), accessibility, outfit],
    )?;
    Ok(())
}

fn list_creator_items_sync(
    conn: &Connection,
    account_id: i64,
    include_unpublished: bool,
) -> rusqlite::Result<Vec<Value>> {
    let mut stmt = conn.prepare(
        "SELECT data FROM custom_avatar_item
         WHERE creator_account_id = ?1
         ORDER BY created_at DESC, custom_avatar_item_id
         LIMIT 1000",
    )?;
    let rows = stmt.query_map([account_id], |row| row.get::<_, String>(0))?;
    let mut out = Vec::new();
    for row in rows {
        let text = row?;
        if let Ok(value) = serde_json::from_str::<Value>(&text) {
            let item = normalize_item(value);
            let accessible = item
                .get("Accessibility")
                .and_then(Value::as_i64)
                .unwrap_or(0)
                != 0;
            if accessible || include_unpublished {
                out.push(item);
            }
        }
    }
    Ok(out)
}

fn list_all_items_sync(conn: &Connection) -> rusqlite::Result<Vec<Value>> {
    let mut stmt = conn.prepare(
        "SELECT data FROM custom_avatar_item ORDER BY created_at DESC, custom_avatar_item_id",
    )?;
    let rows = stmt.query_map([], |row| row.get::<_, String>(0))?;
    let mut out = Vec::new();
    for row in rows {
        let text = row?;
        if let Ok(value) = serde_json::from_str::<Value>(&text) {
            out.push(normalize_item(value));
        }
    }
    Ok(out)
}

/// All custom items the account owns or created, oldest first by when they became theirs.
pub(crate) fn owned_items_sync(conn: &Connection, account_id: i64) -> rusqlite::Result<Vec<Value>> {
    let mut stmt = conn.prepare(
        "SELECT c.data FROM custom_avatar_item c
         LEFT JOIN inventory_custom i
           ON i.custom_avatar_item_id = c.custom_avatar_item_id AND i.account_id = ?1
         WHERE c.creator_account_id = ?1 OR i.account_id = ?1
         ORDER BY COALESCE(i.acquired_at, c.created_at) ASC, c.custom_avatar_item_id",
    )?;
    let rows = stmt.query_map([account_id], |row| row.get::<_, String>(0))?;
    let mut out = Vec::new();
    for row in rows {
        let text = row?;
        if let Ok(value) = serde_json::from_str::<Value>(&text) {
            out.push(normalize_item(value));
        }
    }
    Ok(out)
}

/// Give a custom item to an account. Returns false when the account already owns it.
pub(crate) fn grant_item_sync(
    conn: &Connection,
    account_id: i64,
    item_id: &str,
) -> rusqlite::Result<bool> {
    let inserted = conn.execute(
        "INSERT OR IGNORE INTO inventory_custom (account_id, custom_avatar_item_id, acquired_at)
         VALUES (?1, ?2, ?3)",
        params![account_id, item_id, now_iso()],
    )?;
    Ok(inserted > 0)
}

pub(crate) fn owned_item_ids_sync(conn: &Connection, account_id: i64, item_id: &str) -> bool {
    let owned = conn
        .query_row(
            "SELECT EXISTS(SELECT 1 FROM inventory_custom WHERE account_id = ?1 AND lower(custom_avatar_item_id) = lower(?2))",
            params![account_id, item_id],
            |row| row.get::<_, i64>(0),
        )
        .unwrap_or(0)
        != 0;
    if owned {
        return true;
    }
    get_item_case_sync(conn, item_id)
        .ok()
        .flatten()
        .and_then(|item| item.get("CreatorAccountId").and_then(Value::as_i64))
        == Some(account_id)
}

fn get_save_sync(conn: &Connection, item_id: &str, id: i64) -> rusqlite::Result<Option<SaveRow>> {
    conn.query_row(
        "SELECT id, item_id, body_type, unity_asset_id, source_filename, source_hash, thumbnail,
                moderation_image, configuration, description, update_current, created_at
         FROM avatar_studio_save WHERE item_id = ?1 AND id = ?2",
        params![item_id, id],
        |row| {
            Ok(SaveRow {
                id: row.get(0)?,
                item_id: row.get(1)?,
                body_type: row.get(2)?,
                unity_asset_id: row.get(3)?,
                source_filename: row.get(4)?,
                source_hash: row.get(5)?,
                thumbnail: row.get(6)?,
                moderation_image: row.get(7)?,
                configuration: row.get(8)?,
                description: row.get(9)?,
                update_current: row.get(10)?,
                created_at: row.get(11)?,
            })
        },
    )
    .optional()
}

fn list_saves_sync(conn: &Connection, item_id: &str) -> rusqlite::Result<Vec<SaveRow>> {
    let mut stmt = conn.prepare(
        "SELECT id, item_id, body_type, unity_asset_id, source_filename, source_hash, thumbnail,
                moderation_image, configuration, description, update_current, created_at
         FROM avatar_studio_save WHERE item_id = ?1 ORDER BY id DESC",
    )?;
    let rows = stmt.query_map([item_id], |row| {
        Ok(SaveRow {
            id: row.get(0)?,
            item_id: row.get(1)?,
            body_type: row.get(2)?,
            unity_asset_id: row.get(3)?,
            source_filename: row.get(4)?,
            source_hash: row.get(5)?,
            thumbnail: row.get(6)?,
            moderation_image: row.get(7)?,
            configuration: row.get(8)?,
            description: row.get(9)?,
            update_current: row.get(10)?,
            created_at: row.get(11)?,
        })
    })?;
    rows.collect()
}

fn save_dto_sync(conn: &Connection, row: &SaveRow, target: i64) -> Value {
    let mut assets = Vec::new();
    if let Ok(mut stmt) = conn.prepare(
        "SELECT unity_asset_id, target, version, filename, hash, kind
         FROM unity_asset WHERE unity_asset_id = ?1",
    ) {
        if let Ok(rows) = stmt.query_map([&row.unity_asset_id], |r| {
            Ok((
                r.get::<_, String>(0)?,
                r.get::<_, i64>(1)?,
                r.get::<_, i64>(2)?,
                r.get::<_, String>(3)?,
                r.get::<_, String>(4)?,
                r.get::<_, String>(5)?,
            ))
        }) {
            for (unity_id, t, version, filename, hash, kind) in rows.flatten() {
                assets.push((unity_id, t, version, filename, hash, kind));
            }
        }
    }
    let main = assets
        .iter()
        .find(|(_, t, _, _, _, kind)| *t == target && kind == "main");
    let material = assets
        .iter()
        .find(|(_, t, _, _, _, kind)| *t == target && kind == "material");
    let baked: Vec<Value> = assets
        .iter()
        .filter(|(_, _, _, _, _, kind)| kind != "stripped")
        .map(|(unity_id, t, version, filename, hash, _)| {
            json!({
                "UnityAssetId": unity_id,
                "Target": t,
                "Version": version,
                "Filename": filename,
                "Hash": hash
            })
        })
        .collect();
    json!({
        "CustomAvatarItemSaveId": row.id,
        "CustomAvatarItemId": row.item_id,
        "UnityAssetId": row.unity_asset_id,
        "BodyType": row.body_type,
        "CreatedAt": row.created_at,
        "ModifiedAt": row.created_at,
        "Description": row.description,
        "ThumbnailFileName": row.thumbnail,
        "AdditionalConfiguration": row.configuration,
        "SourceUnityAssetFilename": row.source_filename,
        "SourceUnityAssetHash": row.source_hash,
        "ModerationImageFileName": row.moderation_image,
        "UnityAsset": main.map(|a| a.3.clone()),
        "UnityAssetHash": main.map(|a| a.4.clone()),
        "UnityAsset2": material.map(|a| a.3.clone()),
        "UnityAsset2Hash": material.map(|a| a.4.clone()),
        "BakedAssets": baked
    })
}

fn publish_save_sync(conn: &Connection, item_id: &str, save_id: i64) -> rusqlite::Result<bool> {
    let Some(mut item) = get_item_sync(conn, item_id)? else {
        return Ok(false);
    };
    let Some(save) = get_save_sync(conn, item_id, save_id)? else {
        return Ok(false);
    };
    let dto = save_dto_sync(conn, &save, 0);
    let outfit = item
        .get("OutfitType")
        .and_then(Value::as_i64)
        .unwrap_or(OUTFIT_TYPE_CUSTOM_SHIRT);
    let has_main = dto
        .get("UnityAsset")
        .and_then(Value::as_str)
        .is_some_and(|s| !s.is_empty());
    if !has_main && outfit != 1000 {
        return Ok(false);
    }
    let quest = save_dto_sync(conn, &save, 2);
    let mut published = dto.as_object().cloned().unwrap_or_default();
    published.remove("SourceUnityAssetFilename");
    published.remove("SourceUnityAssetHash");
    published.remove("BakedAssets");
    published.insert("OutfitType".into(), json!(outfit));
    published.insert(
        "QuestUnityAssetHash".into(),
        quest.get("UnityAssetHash").cloned().unwrap_or(Value::Null),
    );
    published.insert(
        "QuestUnityAsset2Hash".into(),
        quest.get("UnityAsset2Hash").cloned().unwrap_or(Value::Null),
    );
    let mut saves = item
        .get("CurrentSaves")
        .and_then(Value::as_array)
        .cloned()
        .unwrap_or_default();
    saves.retain(|existing| {
        existing
            .get("BodyType")
            .and_then(Value::as_i64)
            .unwrap_or(-1)
            != save.body_type
    });
    saves.push(Value::Object(published));
    let now = now_iso();
    if let Some(obj) = item.as_object_mut() {
        obj.insert("CurrentSaves".into(), Value::Array(saves));
        obj.insert("ModifiedAt".into(), json!(now));
        obj.insert("ThumbnailImageFilename".into(), json!(save.thumbnail));
        if outfit == 1000 {
            let room_id = serde_json::from_str::<Value>(&save.configuration)
                .ok()
                .and_then(|cfg| {
                    cfg.get("d")
                        .and_then(|d| d.get("d"))
                        .and_then(|d| d.get("r"))
                        .and_then(Value::as_i64)
                })
                .unwrap_or(0);
            obj.insert("CustomBadgeMetadata".into(), json!({ "RoomId": room_id }));
        }
    }
    update_item_sync(conn, &item)?;
    Ok(true)
}

async fn read_multipart(
    state: &AppState,
    req: Request,
) -> Result<(HashMap<String, String>, HashMap<String, UploadFile>), String> {
    let mut multipart = Multipart::from_request(req, state)
        .await
        .map_err(|_| "Expected a multipart form.".to_string())?;
    let mut fields = HashMap::new();
    let mut files = HashMap::new();
    let mut total = 0usize;
    while let Ok(Some(field)) = multipart.next_field().await {
        let name = field.name().unwrap_or("").to_ascii_lowercase();
        let filename = field.file_name().map(|s| s.to_string());
        let content_type = field.content_type().map(|s| s.to_string());
        let is_file = filename.is_some() || content_type.is_some();
        let data = field
            .bytes()
            .await
            .map_err(|e| format!("invalid multipart body: {e}"))?;
        total = total.saturating_add(data.len());
        if total > 128 * 1024 * 1024 {
            return Err("That upload is too large.".into());
        }
        if is_file {
            files.insert(
                name,
                UploadFile {
                    filename,
                    content_type,
                    bytes: data.to_vec(),
                },
            );
        } else if !name.is_empty() {
            fields.insert(name, String::from_utf8_lossy(&data).into_owned());
        }
    }
    Ok((fields, files))
}

async fn store_image_file(
    state: &AppState,
    key: &str,
    content_type: &str,
    bytes: &[u8],
) -> Result<(), Response> {
    store_file(state, key, content_type, bytes)
        .await
        .map_err(|e| internal(format!("could not store image: {e}")))
}

async fn studio_create(
    state: &AppState,
    claims: &TokenClaims,
    account_id: i64,
    body: &Value,
    first_party: bool,
) -> Response {
    let now = now_iso();
    let item_id = Uuid::new_v4().to_string();
    let Some(obj) = body.as_object() else {
        return low_fail(StatusCode::BAD_REQUEST, "Invalid avatar metadata.");
    };
    let slot = obj.get("OutfitType").and_then(Value::as_i64).unwrap_or(0);
    if !valid_slot(slot) {
        return low_fail(StatusCode::BAD_REQUEST, "Unsupported avatar item type.");
    }
    let name = obj
        .get("Name")
        .and_then(Value::as_str)
        .unwrap_or("")
        .trim()
        .to_string();
    if name.is_empty() || name.len() > 128 {
        return low_fail(StatusCode::BAD_REQUEST, "Invalid item name or description.");
    }
    let description = match obj.get("Description") {
        None | Some(Value::Null) => String::new(),
        Some(Value::String(s)) if s.len() <= 4000 => s.clone(),
        _ => return low_fail(StatusCode::BAD_REQUEST, "Invalid item name or description."),
    };
    let price = match obj.get("Price") {
        None | Some(Value::Null) => 0,
        Some(v) => match v.as_i64() {
            Some(p) if (0..=MAX_PLAYER_ITEM_PRICE).contains(&p) || first_party => p,
            _ => return low_fail(StatusCode::BAD_REQUEST, "Invalid item price."),
        },
    };
    let accessibility = match obj.get("Accessibility") {
        None | Some(Value::Null) => 0,
        Some(v) => match v.as_i64() {
            Some(a) if [0, 1, 2].contains(&a) => a,
            _ => return low_fail(StatusCode::BAD_REQUEST, "Invalid accessibility."),
        },
    };
    if accessibility != 0 {
        return low_fail(
            StatusCode::BAD_REQUEST,
            "Create the item privately and publish a built save first.",
        );
    }
    let tags = obj.get("Tags").cloned().unwrap_or_else(|| json!([]));
    if !valid_tags(&tags) {
        return low_fail(StatusCode::BAD_REQUEST, "Invalid avatar tags.");
    }
    let badge_room_id = obj.get("BadgeRoomId").and_then(Value::as_i64).unwrap_or(0);
    if slot == 1000 && (badge_room_id < 0) {
        return low_fail(StatusCode::BAD_REQUEST, "Invalid badge room.");
    }
    let preview_orientation = obj
        .get("PreviewOrientation")
        .and_then(Value::as_i64)
        .unwrap_or(0);

    let creator = if first_party {
        COACH_ACCOUNT_ID
    } else {
        account_id
    };
    let mut conn = state.db.lock().await;
    if first_party && !is_item_admin(claims) {
        return low_fail(StatusCode::FORBIDDEN, "Art team authorization is required.");
    }
    if !first_party {
        if !avatar_allowed(&conn, claims, account_id, slot) {
            return low_fail(
                StatusCode::FORBIDDEN,
                "Avatar Studio authorization is required.",
            );
        }
        if slot == 1000 && !can_manage_room(&conn, claims, account_id, badge_room_id) {
            return low_fail(
                StatusCode::FORBIDDEN,
                "Badge room is not managed by this account.",
            );
        }
    }
    let item = json!({
        "CustomAvatarItemId": item_id,
        "CreatorAccountId": creator,
        "Name": name,
        "Description": description,
        "Price": price,
        "Accessibility": accessibility,
        "ForceCannotPublish": false,
        "IsFeatured": false,
        "IsRecRoomApproved": false,
        "BaseAvatarItemId": null,
        "BaseAvatarItemColor": null,
        "DesignFilename": null,
        "ThumbnailImageFilename": null,
        "CreatedAt": now,
        "ModifiedAt": now,
        "PreviewOrientation": preview_orientation,
        "RankingContext": null,
        "OutfitType": slot,
        "CurrentSaves": [],
        "Tags": tags,
        "IsStudioAuthored": true,
        "CustomBadgeMetadata": if slot == 1000 { json!({ "RoomId": badge_room_id }) } else { Value::Null },
        "RankedEntityId": item_id,
        "PurchaseInfo": null,
        "PurchaseCurrencyType": TOKENS_CURRENCY_TYPE
    });
    if let Err(err) = insert_item_sync(&conn, &item) {
        return internal(format!("could not save item: {err}"));
    }
    let _ = &mut conn;
    upper_ok(normalize_item(item))
}

fn classic_validate_price(value: Option<&Value>) -> Result<i64, String> {
    match value {
        None | Some(Value::Null) => Ok(0),
        Some(v) => {
            let Some(price) = v.as_i64() else {
                return Err("Price must be an integer".into());
            };
            if !(0..=MAX_PLAYER_ITEM_PRICE).contains(&price) {
                return Err(format!("Price must be <= {MAX_PLAYER_ITEM_PRICE}"));
            }
            if price > 0 && price < MIN_PLAYER_ITEM_PRICE {
                return Err(format!("Price must be 0 or >= {MIN_PLAYER_ITEM_PRICE}"));
            }
            Ok(price)
        }
    }
}

async fn classic_create(
    state: &AppState,
    account_id: i64,
    meta: &Value,
    mut files: HashMap<String, UploadFile>,
) -> Response {
    let Some(obj) = meta.as_object() else {
        return upper_fail(StatusCode::BAD_REQUEST, "metadata must be a JSON object");
    };
    let name = obj.get("Name").and_then(Value::as_str).unwrap_or("");
    if name.trim().is_empty() {
        return upper_fail(StatusCode::BAD_REQUEST, "Name is required");
    }
    let Some(base_id) = obj.get("BaseAvatarItemId").and_then(Value::as_i64) else {
        return upper_fail(StatusCode::BAD_REQUEST, "BaseAvatarItemId is required");
    };
    let Some(base_color) = obj.get("BaseAvatarItemColor").and_then(Value::as_str) else {
        return upper_fail(StatusCode::BAD_REQUEST, "BaseAvatarItemColor is required");
    };
    let price = match classic_validate_price(obj.get("Price")) {
        Ok(p) => p,
        Err(e) => return upper_fail(StatusCode::BAD_REQUEST, &e),
    };
    let Some(thumbnail) = files.remove("thumbnailimage") else {
        return upper_fail(StatusCode::BAD_REQUEST, "thumbnailImage is required");
    };
    let Some(design) = files.remove("design") else {
        return upper_fail(StatusCode::BAD_REQUEST, "design is required");
    };
    if thumbnail.bytes.len() > MAX_FILE_BYTES || design.bytes.len() > MAX_FILE_BYTES {
        return upper_fail(
            StatusCode::PAYLOAD_TOO_LARGE,
            "An image exceeds the upload limit",
        );
    }
    let Some((thumb_ext, thumb_ct)) = sniff_image(&thumbnail.bytes) else {
        return upper_fail(
            StatusCode::BAD_REQUEST,
            "thumbnailImage is not a PNG or JPEG image",
        );
    };
    let Some((design_ext, design_ct)) = sniff_image(&design.bytes) else {
        return upper_fail(StatusCode::BAD_REQUEST, "design is not a PNG or JPEG image");
    };
    let id = Uuid::new_v4().to_string();
    let date = chrono::Utc::now().format("%Y-%m-%d").to_string();
    let prefix = format!("avatar-item/{date}/{id}");
    let thumb_name = format!("{prefix}-thumb.{thumb_ext}");
    let design_name = format!("{prefix}-design.{design_ext}");
    if let Err(resp) = store_image_file(
        state,
        &format!("image/{thumb_name}"),
        thumb_ct,
        &thumbnail.bytes,
    )
    .await
    {
        return resp;
    }
    if let Err(resp) = store_image_file(
        state,
        &format!("image/{design_name}"),
        design_ct,
        &design.bytes,
    )
    .await
    {
        return resp;
    }
    let now = now_iso();
    let description = obj
        .get("Description")
        .and_then(Value::as_str)
        .unwrap_or("")
        .to_string();
    let accessibility = obj
        .get("Accessibility")
        .and_then(Value::as_i64)
        .unwrap_or(0);
    let preview_orientation = obj
        .get("PreviewOrientation")
        .and_then(Value::as_i64)
        .unwrap_or(0);
    let item = json!({
        "CustomAvatarItemId": id,
        "CreatorAccountId": account_id,
        "Name": name,
        "Description": description,
        "Price": price,
        "Accessibility": accessibility,
        "ForceCannotPublish": false,
        "IsFeatured": false,
        "IsRecRoomApproved": false,
        "BaseAvatarItemId": base_id,
        "BaseAvatarItemColor": base_color,
        "DesignFilename": design_name,
        "ThumbnailImageFilename": thumb_name,
        "CreatedAt": now,
        "ModifiedAt": now,
        "PreviewOrientation": preview_orientation,
        "OutfitType": OUTFIT_TYPE_CUSTOM_SHIRT,
        "CurrentSaves": [],
        "Tags": [],
        "CustomBadgeMetadata": null,
        "RankedEntityId": id,
        "RankingContext": null,
        "PurchaseInfo": null,
        "PurchaseCurrencyType": TOKENS_CURRENCY_TYPE
    });
    let conn = state.db.lock().await;
    if let Err(err) = insert_item_sync(&conn, &item) {
        return internal(format!("could not save item: {err}"));
    }
    upper_ok(normalize_item(item))
}

async fn create_item(
    State(state): State<AppState>,
    headers: HeaderMap,
    uri: Uri,
    req: Request,
) -> Response {
    let Ok(claims) = require_claims(&state, &headers) else {
        return StatusCode::UNAUTHORIZED.into_response();
    };
    let Some(account_id) = claims.account_id() else {
        return StatusCode::UNAUTHORIZED.into_response();
    };
    if let Err(resp) = ensure_schema(&state).await {
        return resp;
    }
    let first_party = uri.path().ends_with("/firstParty");
    let content_type = headers
        .get(header::CONTENT_TYPE)
        .and_then(|v| v.to_str().ok())
        .unwrap_or("")
        .to_ascii_lowercase();
    if content_type.contains("application/json") {
        let bytes = match to_bytes(req.into_body(), 4 * 1024 * 1024).await {
            Ok(b) => b,
            Err(_) => return low_fail(StatusCode::BAD_REQUEST, "Invalid avatar metadata."),
        };
        let body: Value = match serde_json::from_slice(&bytes) {
            Ok(v) => v,
            Err(_) => return low_fail(StatusCode::BAD_REQUEST, "Invalid avatar metadata."),
        };
        return studio_create(&state, &claims, account_id, &body, first_party).await;
    }
    let (fields, files) = match read_multipart(&state, req).await {
        Ok(v) => v,
        Err(e) => return low_fail(StatusCode::BAD_REQUEST, &e),
    };
    let Some(raw_meta) = fields.get("metadata") else {
        return low_fail(StatusCode::BAD_REQUEST, "metadata is required");
    };
    let meta: Value = match serde_json::from_str(raw_meta) {
        Ok(v @ Value::Object(_)) => v,
        _ => return low_fail(StatusCode::BAD_REQUEST, "metadata is not valid JSON"),
    };
    let has_classic_files = files.contains_key("thumbnailimage") || files.contains_key("design");
    let has_base = meta
        .as_object()
        .is_some_and(|obj| obj.get("BaseAvatarItemId").is_some());
    if has_base || has_classic_files {
        classic_create(&state, account_id, &meta, files).await
    } else {
        studio_create(&state, &claims, account_id, &meta, first_party).await
    }
}

async fn creation_allowed(State(state): State<AppState>, headers: HeaderMap) -> Response {
    let Some(claims) = optional_claims(&state, &headers) else {
        return Json(json!(false)).into_response();
    };
    let Some(account_id) = claims.account_id() else {
        return Json(json!(false)).into_response();
    };
    let _ = ensure_schema(&state).await;
    let conn = state.db.lock().await;
    let allowed = is_item_admin(&claims)
        || (access_flags_sync(&conn, account_id) != 0
            && has_studio_access(&conn, &claims, account_id));
    Json(json!(allowed)).into_response()
}

async fn creation_enabled() -> Json<Value> {
    Json(json!(true))
}

async fn rendering_enabled() -> Json<Value> {
    Json(json!(true))
}

async fn min_price() -> Json<Value> {
    Json(json!(MIN_PLAYER_ITEM_PRICE))
}

async fn get_item(
    State(state): State<AppState>,
    headers: HeaderMap,
    Path(id): Path<String>,
    uri: Uri,
) -> Response {
    if let Err(resp) = ensure_schema(&state).await {
        return resp;
    }
    let viewer = optional_claims(&state, &headers).and_then(|c| c.account_id());
    let viewer_staff = optional_claims(&state, &headers).is_some_and(|c| is_item_admin(&c));
    let conn = state.db.lock().await;
    let item = match get_item_case_sync(&conn, &id) {
        Ok(Some(v)) => v,
        Ok(None) => return StatusCode::NOT_FOUND.into_response(),
        Err(e) => return internal(format!("database error: {e}")),
    };
    let accessibility = item
        .get("Accessibility")
        .and_then(Value::as_i64)
        .unwrap_or(0);
    let creator = item
        .get("CreatorAccountId")
        .and_then(Value::as_i64)
        .unwrap_or(0);
    if accessibility == 0 && viewer != Some(creator) && !viewer_staff {
        return StatusCode::FORBIDDEN.into_response();
    }
    let item = if query_get(uri.query(), "unityAssetTarget").as_deref() == Some("2") {
        quest_item_sync(item)
    } else {
        item
    };
    Json(item).into_response()
}

async fn my_items(State(state): State<AppState>, headers: HeaderMap, uri: Uri) -> Response {
    let Ok(claims) = require_claims(&state, &headers) else {
        return StatusCode::UNAUTHORIZED.into_response();
    };
    let Some(account_id) = claims.account_id() else {
        return StatusCode::UNAUTHORIZED.into_response();
    };
    if let Err(resp) = ensure_schema(&state).await {
        return resp;
    }
    let conn = state.db.lock().await;
    let items = match list_creator_items_sync(&conn, account_id, true) {
        Ok(v) => v,
        Err(e) => return internal(format!("database error: {e}")),
    };
    let skip = query_get(uri.query(), "skip")
        .and_then(|s| s.parse::<usize>().ok())
        .unwrap_or(0);
    let take = query_get(uri.query(), "take")
        .and_then(|s| s.parse::<usize>().ok())
        .unwrap_or(100)
        .clamp(1, 10000);
    let total = items.len();
    let page: Vec<Value> = items.into_iter().skip(skip).take(take).collect();
    Json(json!({ "Results": page, "TotalResults": total })).into_response()
}

async fn from_creator(
    State(state): State<AppState>,
    headers: HeaderMap,
    Path(account_id): Path<i64>,
) -> Response {
    if let Err(resp) = ensure_schema(&state).await {
        return resp;
    }
    let viewer = optional_claims(&state, &headers).and_then(|c| c.account_id());
    let conn = state.db.lock().await;
    let items = match list_creator_items_sync(&conn, account_id, viewer == Some(account_id)) {
        Ok(v) => v,
        Err(e) => return internal(format!("database error: {e}")),
    };
    let total = items.len();
    Json(json!({ "Results": items, "TotalResults": total })).into_response()
}

fn parse_bulk_ids(query: Option<&str>, body: &[u8], content_type: &str) -> Vec<String> {
    let mut raw: Vec<String> = query_pairs(query)
        .into_iter()
        .filter(|(k, _)| k.eq_ignore_ascii_case("customAvatarItemIds"))
        .map(|(_, v)| v)
        .collect();
    let text = String::from_utf8_lossy(body);
    if content_type.contains("application/json") {
        if let Ok(value) = serde_json::from_str::<Value>(&text) {
            let values = value
                .get("customAvatarItemIds")
                .or_else(|| value.get("customavataritemids"))
                .cloned();
            if let Some(arr) = values.and_then(|v| v.as_array().cloned()) {
                for v in arr {
                    if let Some(s) = v.as_str() {
                        raw.push(s.to_string());
                    }
                }
            }
        }
    } else {
        for pair in text.split('&') {
            if let Some((key, value)) = pair.split_once('=') {
                let key = percent_decode(key);
                if key.eq_ignore_ascii_case("customAvatarItemIds") {
                    raw.push(percent_decode(value));
                }
            }
        }
    }
    let mut seen = HashSet::new();
    raw.into_iter()
        .flat_map(|value| {
            value
                .split(',')
                .map(|s| s.trim().to_string())
                .collect::<Vec<_>>()
        })
        .filter(|s| !s.is_empty() && seen.insert(s.to_ascii_lowercase()))
        .collect()
}

async fn bulk_items(
    State(state): State<AppState>,
    headers: HeaderMap,
    uri: Uri,
    body: axum::body::Bytes,
) -> Response {
    let Ok(claims) = require_claims(&state, &headers) else {
        return StatusCode::UNAUTHORIZED.into_response();
    };
    let Some(account_id) = claims.account_id() else {
        return StatusCode::UNAUTHORIZED.into_response();
    };
    if let Err(resp) = ensure_schema(&state).await {
        return resp;
    }
    let content_type = headers
        .get(header::CONTENT_TYPE)
        .and_then(|v| v.to_str().ok())
        .unwrap_or("")
        .to_ascii_lowercase();
    let ids = parse_bulk_ids(uri.query(), &body, &content_type);
    if ids.len() > BULK_CAP {
        return Json(json!([])).into_response();
    }
    let quest = query_get(uri.query(), "unityAssetTarget").as_deref() == Some("2");
    let manages = is_item_admin(&claims);
    let conn = state.db.lock().await;
    let mut out = Vec::new();
    for id in ids {
        if let Ok(Some(item)) = get_item_case_sync(&conn, &id) {
            let accessibility = item
                .get("Accessibility")
                .and_then(Value::as_i64)
                .unwrap_or(0);
            let creator = item
                .get("CreatorAccountId")
                .and_then(Value::as_i64)
                .unwrap_or(0);
            if accessibility != 0 || creator == account_id || manages {
                out.push(if quest { quest_item_sync(item) } else { item });
            }
        }
    }
    Json(Value::Array(out)).into_response()
}

async fn featured_items(State(state): State<AppState>, _uri: Uri) -> Response {
    if let Err(resp) = ensure_schema(&state).await {
        return resp;
    }
    let conn = state.db.lock().await;
    let items = list_all_items_sync(&conn).unwrap_or_default();
    let out: Vec<Value> = items
        .into_iter()
        .filter(|item| {
            item.get("Accessibility")
                .and_then(Value::as_i64)
                .unwrap_or(0)
                != 0
                && item
                    .get("IsFeatured")
                    .and_then(Value::as_bool)
                    .unwrap_or(false)
        })
        .collect();
    Json(Value::Array(out)).into_response()
}

async fn hot_items(State(state): State<AppState>, uri: Uri) -> Response {
    if let Err(resp) = ensure_schema(&state).await {
        return resp;
    }
    let take = query_get(uri.query(), "take")
        .and_then(|s| s.parse::<usize>().ok())
        .unwrap_or(50)
        .min(200);
    let conn = state.db.lock().await;
    let items = list_all_items_sync(&conn).unwrap_or_default();
    let out: Vec<Value> = items
        .into_iter()
        .filter(|item| {
            item.get("Accessibility")
                .and_then(Value::as_i64)
                .unwrap_or(0)
                != 0
        })
        .take(take)
        .collect();
    Json(Value::Array(out)).into_response()
}

async fn search_items(State(state): State<AppState>, headers: HeaderMap, uri: Uri) -> Response {
    if let Err(resp) = ensure_schema(&state).await {
        return resp;
    }
    let viewer = optional_claims(&state, &headers).and_then(|c| c.account_id());
    let query = uri.query().unwrap_or("");
    let search = query_get(Some(query), "searchQuery")
        .unwrap_or_default()
        .to_ascii_lowercase();
    let outfit_types: HashSet<i64> = query_pairs(Some(query))
        .into_iter()
        .filter(|(k, _)| {
            k.eq_ignore_ascii_case("outfitTypes") || k.eq_ignore_ascii_case("outfitType")
        })
        .flat_map(|(_, v)| {
            v.split(',')
                .filter_map(|s| s.trim().parse::<i64>().ok())
                .collect::<Vec<_>>()
        })
        .collect();
    let include_coach = query_get(Some(query), "includeCoachItems")
        .map(|v| !v.eq_ignore_ascii_case("false"))
        .unwrap_or(true);
    let creator_filter =
        query_get(Some(query), "creatorAccountId").and_then(|s| s.parse::<i64>().ok());
    let min_price = query_get(Some(query), "minPrice").and_then(|s| s.parse::<i64>().ok());
    let max_price = query_get(Some(query), "maxPrice").and_then(|s| s.parse::<i64>().ok());
    let is_owned =
        query_get(Some(query), "isOwned").is_some_and(|v| v.eq_ignore_ascii_case("true"));
    let skip = query_get(Some(query), "skip")
        .and_then(|s| s.parse::<usize>().ok())
        .unwrap_or(0);
    let take = query_get(Some(query), "take")
        .and_then(|s| s.parse::<usize>().ok())
        .unwrap_or(50)
        .min(200);
    let quest = query_get(Some(query), "unityAssetTarget").as_deref() == Some("2");
    let conn = state.db.lock().await;
    let owned_ids: HashSet<String> = if is_owned {
        match account_id_from_optional(viewer) {
            Some(id) if viewer == Some(id) => {
                let mut set = HashSet::new();
                if let Ok(items) = owned_items_sync(&conn, id) {
                    for item in items {
                        set.insert(item_id_of(&item).to_ascii_lowercase());
                    }
                }
                set
            }
            _ => HashSet::new(),
        }
    } else {
        HashSet::new()
    };
    let mut items = list_all_items_sync(&conn).unwrap_or_default();
    items.retain(|item| {
        let accessibility = item
            .get("Accessibility")
            .and_then(Value::as_i64)
            .unwrap_or(0);
        let creator = item
            .get("CreatorAccountId")
            .and_then(Value::as_i64)
            .unwrap_or(0);
        if accessibility == 0 {
            return false;
        }
        if !include_coach && creator == COACH_ACCOUNT_ID {
            return false;
        }
        if !outfit_types.is_empty()
            && !outfit_types.contains(&item.get("OutfitType").and_then(Value::as_i64).unwrap_or(0))
        {
            return false;
        }
        if let Some(c) = creator_filter {
            if creator != c {
                return false;
            }
        }
        let price = item.get("Price").and_then(Value::as_i64).unwrap_or(0);
        if min_price.is_some_and(|m| price < m) || max_price.is_some_and(|m| price > m) {
            return false;
        }
        if is_owned && !owned_ids.contains(&item_id_of(item).to_ascii_lowercase()) {
            return false;
        }
        if !search.is_empty() {
            let name = item
                .get("Name")
                .and_then(Value::as_str)
                .unwrap_or("")
                .to_ascii_lowercase();
            let desc = item
                .get("Description")
                .and_then(Value::as_str)
                .unwrap_or("")
                .to_ascii_lowercase();
            if !name.contains(&search)
                && !desc.contains(&search)
                && !item_id_of(item).to_ascii_lowercase().contains(&search)
            {
                return false;
            }
        }
        true
    });
    let page: Vec<Value> = items
        .into_iter()
        .skip(skip)
        .take(take)
        .map(|item| if quest { quest_item_sync(item) } else { item })
        .collect();
    Json(Value::Array(page)).into_response()
}

fn account_id_from_optional(viewer: Option<i64>) -> Option<i64> {
    viewer
}

async fn update_item(
    State(state): State<AppState>,
    headers: HeaderMap,
    Path(id): Path<String>,
    body: axum::body::Bytes,
) -> Response {
    let Ok(claims) = require_claims(&state, &headers) else {
        return StatusCode::UNAUTHORIZED.into_response();
    };
    let Some(account_id) = claims.account_id() else {
        return StatusCode::UNAUTHORIZED.into_response();
    };
    if let Err(resp) = ensure_schema(&state).await {
        return resp;
    }
    let patch: Value = match serde_json::from_slice(&body) {
        Ok(v @ Value::Object(_)) => v,
        _ => return low_fail(StatusCode::BAD_REQUEST, "Invalid avatar metadata."),
    };
    let conn = state.db.lock().await;
    let mut item = match get_item_case_sync(&conn, &id) {
        Ok(Some(v)) => v,
        Ok(None) => return upper_fail(StatusCode::NOT_FOUND, "No such item"),
        Err(e) => return internal(format!("database error: {e}")),
    };
    let creator = item
        .get("CreatorAccountId")
        .and_then(Value::as_i64)
        .unwrap_or(0);
    let studio_authored = item
        .get("IsStudioAuthored")
        .and_then(Value::as_bool)
        .unwrap_or(false);
    if creator != account_id && !claims.is_staff() {
        return upper_fail(StatusCode::FORBIDDEN, "Not your item");
    }
    let name = patch.get("Name").and_then(Value::as_str);
    if let Some(name) = name {
        let trimmed = name.trim();
        if trimmed.is_empty() || trimmed.len() > 128 {
            return upper_fail(StatusCode::BAD_REQUEST, "Invalid avatar metadata.");
        }
        item["Name"] = json!(trimmed);
    }
    if let Some(desc) = patch.get("Description").and_then(Value::as_str) {
        if desc.len() > 4000 {
            return upper_fail(StatusCode::BAD_REQUEST, "Invalid avatar metadata.");
        }
        item["Description"] = json!(desc);
    }
    if let Some(price_v) = patch.get("Price").filter(|v| !v.is_null()) {
        let Some(price) = price_v.as_i64() else {
            return upper_fail(StatusCode::BAD_REQUEST, "Invalid avatar metadata.");
        };
        if !(0..=MAX_PLAYER_ITEM_PRICE).contains(&price)
            || (!studio_authored && price > 0 && price < MIN_PLAYER_ITEM_PRICE)
        {
            return upper_fail(StatusCode::BAD_REQUEST, "Invalid avatar metadata.");
        }
        item["Price"] = json!(price);
    }
    if let Some(access_v) = patch.get("Accessibility").filter(|v| !v.is_null()) {
        let Some(accessibility) = access_v.as_i64() else {
            return upper_fail(StatusCode::BAD_REQUEST, "Invalid avatar metadata.");
        };
        if ![0, 1, 2].contains(&accessibility) {
            return upper_fail(StatusCode::BAD_REQUEST, "Invalid avatar metadata.");
        }
        if studio_authored && accessibility != 0 {
            let has_saves = item
                .get("CurrentSaves")
                .and_then(Value::as_array)
                .is_some_and(|a| !a.is_empty());
            if !has_saves {
                return low_fail(
                    StatusCode::BAD_REQUEST,
                    "Publish a built save before making the item public.",
                );
            }
        }
        item["Accessibility"] = json!(accessibility);
    }
    if let Some(tags) = patch.get("Tags").filter(|v| !v.is_null()) {
        if !valid_tags(tags) {
            return upper_fail(StatusCode::BAD_REQUEST, "Invalid avatar metadata.");
        }
        item["Tags"] = tags.clone();
    }
    item["ModifiedAt"] = json!(now_iso());
    if let Err(err) = update_item_sync(&conn, &item) {
        return internal(format!("could not save item: {err}"));
    }
    upper_ok(normalize_item(item))
}

async fn delete_item(
    State(state): State<AppState>,
    headers: HeaderMap,
    Path(id): Path<String>,
) -> Response {
    let Ok(claims) = require_claims(&state, &headers) else {
        return StatusCode::UNAUTHORIZED.into_response();
    };
    let Some(account_id) = claims.account_id() else {
        return StatusCode::UNAUTHORIZED.into_response();
    };
    if let Err(resp) = ensure_schema(&state).await {
        return resp;
    }
    let conn = state.db.lock().await;
    let item = match get_item_case_sync(&conn, &id) {
        Ok(Some(v)) => v,
        Ok(None) => return upper_fail(StatusCode::NOT_FOUND, "No such item"),
        Err(e) => return internal(format!("database error: {e}")),
    };
    let creator = item
        .get("CreatorAccountId")
        .and_then(Value::as_i64)
        .unwrap_or(0);
    if creator == COACH_ACCOUNT_ID {
        return upper_fail(StatusCode::FORBIDDEN, "First-party items cannot be deleted");
    }
    if creator != account_id && !claims.is_staff() {
        return upper_fail(StatusCode::FORBIDDEN, "Not your item");
    }
    let item_id = item_id_of(&item);
    let keys: Vec<String> = ["ThumbnailImageFilename", "DesignFilename"]
        .iter()
        .filter_map(|key| item.get(*key).and_then(Value::as_str).map(String::from))
        .collect();
    if let Err(err) = conn.execute(
        "DELETE FROM custom_avatar_item WHERE custom_avatar_item_id = ?1",
        [&item_id],
    ) {
        return internal(format!("could not delete item: {err}"));
    }
    let _ = conn.execute(
        "DELETE FROM avatar_studio_save WHERE item_id = ?1",
        [&item_id],
    );
    let _ = conn.execute(
        "DELETE FROM inventory_custom WHERE custom_avatar_item_id = ?1",
        [&item_id],
    );
    drop(conn);
    for key in keys {
        let _ = delete_file(&state, &format!("image/{key}")).await;
        let _ = delete_file(&state, &key).await;
    }
    upper_ok(item)
}

async fn list_saves(
    State(state): State<AppState>,
    headers: HeaderMap,
    Path(id): Path<String>,
    uri: Uri,
) -> Response {
    let Ok(claims) = require_claims(&state, &headers) else {
        return StatusCode::UNAUTHORIZED.into_response();
    };
    let Some(account_id) = claims.account_id() else {
        return StatusCode::UNAUTHORIZED.into_response();
    };
    if let Err(resp) = ensure_schema(&state).await {
        return resp;
    }
    let conn = state.db.lock().await;
    let Some(item) = get_item_case_sync(&conn, &id).ok().flatten() else {
        return StatusCode::NOT_FOUND.into_response();
    };
    let creator = item
        .get("CreatorAccountId")
        .and_then(Value::as_i64)
        .unwrap_or(0);
    if creator != account_id && !claims.is_staff() {
        return StatusCode::FORBIDDEN.into_response();
    }
    let rows = list_saves_sync(&conn, &item_id_of(&item)).unwrap_or_default();
    let skip = query_get(uri.query(), "skip")
        .and_then(|s| s.parse::<usize>().ok())
        .unwrap_or(0);
    let take = query_get(uri.query(), "take")
        .and_then(|s| s.parse::<usize>().ok())
        .unwrap_or(100)
        .clamp(1, 10000);
    let total = rows.len();
    let results: Vec<Value> = rows
        .iter()
        .skip(skip)
        .take(take)
        .map(|row| save_dto_sync(&conn, row, 0))
        .collect();
    low_ok(json!({ "Results": results, "TotalResults": total }))
}

fn json_config_room(config: &str) -> Option<i64> {
    let value: Value = serde_json::from_str(config).ok()?;
    let room = value
        .get("d")
        .and_then(|d| d.get("d"))
        .and_then(|d| d.get("r"));
    match room {
        None | Some(Value::Null) => Some(0),
        Some(v) => v.as_i64().filter(|r| *r >= 0),
    }
}

async fn create_save(
    State(state): State<AppState>,
    headers: HeaderMap,
    Path(id): Path<String>,
    body: axum::body::Bytes,
) -> Response {
    let Ok(claims) = require_claims(&state, &headers) else {
        return StatusCode::UNAUTHORIZED.into_response();
    };
    let Some(account_id) = claims.account_id() else {
        return StatusCode::UNAUTHORIZED.into_response();
    };
    if let Err(resp) = ensure_schema(&state).await {
        return resp;
    }
    let body: Value = match serde_json::from_slice(&body) {
        Ok(v @ Value::Object(_)) => v,
        _ => return low_fail(StatusCode::BAD_REQUEST, "Invalid avatar save."),
    };
    let (item_id, outfit, accessibility, prior) = {
        let conn = state.db.lock().await;
        let Some(item) = get_item_case_sync(&conn, &id).ok().flatten() else {
            return StatusCode::NOT_FOUND.into_response();
        };
        let creator = item
            .get("CreatorAccountId")
            .and_then(Value::as_i64)
            .unwrap_or(0);
        let outfit = item
            .get("OutfitType")
            .and_then(Value::as_i64)
            .unwrap_or(OUTFIT_TYPE_CUSTOM_SHIRT);
        if (creator != account_id && !claims.is_staff())
            || !avatar_allowed(&conn, &claims, account_id, outfit)
        {
            return StatusCode::FORBIDDEN.into_response();
        }
        let item_id = item_id_of(&item);
        let accessibility = item
            .get("Accessibility")
            .and_then(Value::as_i64)
            .unwrap_or(0);
        let prior =
            if let Some(existing_id) = body.get("ExistingUnityAssetId").and_then(Value::as_str) {
                conn.query_row(
                    "SELECT source_filename, source_hash, unity_asset_id, body_type, configuration
                 FROM avatar_studio_save
                 WHERE item_id = ?1 AND unity_asset_id = ?2
                 ORDER BY id DESC LIMIT 1",
                    params![item_id, existing_id],
                    |row| {
                        Ok((
                            row.get::<_, String>(0)?,
                            row.get::<_, String>(1)?,
                            row.get::<_, String>(2)?,
                            row.get::<_, i64>(3)?,
                            row.get::<_, String>(4)?,
                        ))
                    },
                )
                .optional()
                .ok()
                .flatten()
            } else {
                None
            };
        (item_id, outfit, accessibility, prior)
    };

    let body_type = match body.get("BodyType").and_then(Value::as_i64) {
        Some(v) if (0..=4).contains(&v) => v,
        _ => return low_fail(StatusCode::BAD_REQUEST, "Invalid avatar save."),
    };
    let thumbnail_name = match body.get("ThumbnailFileName").and_then(Value::as_str) {
        Some(name) if safe_name(name) => name.to_string(),
        _ => return low_fail(StatusCode::BAD_REQUEST, "Invalid avatar save."),
    };
    let configuration = match body.get("AdditionalConfiguration").and_then(Value::as_str) {
        Some(cfg) if cfg.len() <= 1024 * 1024 && serde_json::from_str::<Value>(cfg).is_ok() => {
            cfg.to_string()
        }
        _ => {
            return low_fail(
                StatusCode::BAD_REQUEST,
                "Invalid additional configuration JSON.",
            );
        }
    };
    let description = body
        .get("SaveDescription")
        .and_then(Value::as_str)
        .map(String::from);
    if description.as_ref().is_some_and(|d| d.len() > 4000) {
        return low_fail(StatusCode::BAD_REQUEST, "Invalid avatar save.");
    }
    let update_current = body
        .get("UpdateCurrentSaveIfPrivate")
        .and_then(Value::as_bool)
        .unwrap_or(false);

    let mut source_filename = String::new();
    let mut source_hash = String::new();
    let mut unity_id = Uuid::new_v4().to_string();
    let mut new_source: Option<(String, String)> = None;
    if let Some(file) = body.get("NewUnityAssetFile").and_then(Value::as_object) {
        let Some(filename) = file.get("Filename").and_then(Value::as_str) else {
            return low_fail(StatusCode::BAD_REQUEST, "Invalid source filename.");
        };
        if !safe_name(filename) {
            return low_fail(StatusCode::BAD_REQUEST, "Invalid source filename.");
        }
        let expected_hash = file.get("Hash").and_then(Value::as_str).unwrap_or("");
        source_filename = filename.to_string();
        new_source = Some((filename.to_string(), expected_hash.to_string()));
    } else if let Some(prior) = prior {
        source_filename = prior.0;
        source_hash = prior.1;
        if prior.3 == body_type && prior.4 == configuration {
            unity_id = prior.2;
        }
    } else {
        return low_fail(
            StatusCode::BAD_REQUEST,
            "A new or existing source asset is required.",
        );
    }

    if let Some((filename, expected_hash)) = new_source {
        let key = format!("avatarunityasset/{filename}");
        let owner = {
            let conn = state.db.lock().await;
            conn.query_row(
                "SELECT player_id FROM media_files
                 WHERE key = ?1 AND kind = 'avatarunityasset' AND deleted_at IS NULL
                 ORDER BY file_id DESC LIMIT 1",
                [&key],
                |row| row.get::<_, i64>(0),
            )
            .optional()
            .ok()
            .flatten()
        };
        if owner.is_some_and(|owner| owner != account_id) {
            return low_fail(
                StatusCode::FORBIDDEN,
                "Source upload does not belong to this account.",
            );
        }
        let Some((bytes, _)) = read_file(&state, &key).await.ok().flatten() else {
            return low_fail(StatusCode::BAD_REQUEST, "Missing source asset.");
        };
        let computed = base64_sha256(&bytes);
        if expected_hash.is_empty() || expected_hash != computed {
            return low_fail(
                StatusCode::BAD_REQUEST,
                "Source hash does not match uploaded bytes.",
            );
        }
        source_hash = computed;
        if outfit == 1000 {
            if bytes.len() > MAX_THUMBNAIL_BYTES {
                return low_fail(
                    StatusCode::BAD_REQUEST,
                    "Missing or oversized badge source.",
                );
            }
            if sniff_image(&bytes).is_none() {
                return low_fail(
                    StatusCode::BAD_REQUEST,
                    "Badge source must be a PNG or JPEG image.",
                );
            }
        }
    }

    if outfit == 1000 {
        let config: Value = serde_json::from_str(&configuration).unwrap_or(Value::Null);
        if config.get("v").and_then(Value::as_i64) != Some(1)
            || config
                .get("d")
                .and_then(|d| d.get("o"))
                .and_then(Value::as_i64)
                != Some(1000)
        {
            return low_fail(StatusCode::BAD_REQUEST, "Invalid badge configuration.");
        }
        let Some(badge_room) = json_config_room(&configuration) else {
            return low_fail(StatusCode::BAD_REQUEST, "Invalid badge configuration.");
        };
        if body_type != 4 {
            return low_fail(
                StatusCode::BAD_REQUEST,
                "Badge images require the body-agnostic body type.",
            );
        }
        let conn = state.db.lock().await;
        if !can_manage_room(&conn, &claims, account_id, badge_room) {
            return low_fail(
                StatusCode::FORBIDDEN,
                "Badge room is not managed by this account.",
            );
        }
    }

    // The thumbnail and moderation image must be uploads owned by the caller when known.
    for name in [
        Some(thumbnail_name.as_str()),
        body.get("ModerationImageFileName").and_then(Value::as_str),
    ]
    .into_iter()
    .flatten()
    {
        if !safe_name(name) {
            return low_fail(StatusCode::BAD_REQUEST, "Invalid image filename.");
        }
        let key = format!("image/{name}");
        let owner = {
            let conn = state.db.lock().await;
            conn.query_row(
                "SELECT player_id FROM media_files
                 WHERE key = ?1 AND deleted_at IS NULL ORDER BY file_id DESC LIMIT 1",
                [&key],
                |row| row.get::<_, i64>(0),
            )
            .optional()
            .ok()
            .flatten()
        };
        if owner.is_some_and(|owner| owner != 0 && owner != account_id) {
            return low_fail(
                StatusCode::FORBIDDEN,
                "Image upload does not belong to this account.",
            );
        }
        let exists = read_file(&state, &key).await.ok().flatten().is_some();
        if !exists && read_file(&state, name).await.ok().flatten().is_none() {
            return low_fail(StatusCode::BAD_REQUEST, "Missing avatar image.");
        }
    }

    let moderation_image = body
        .get("ModerationImageFileName")
        .and_then(Value::as_str)
        .map(String::from);
    let saved_id = {
        let conn = state.db.lock().await;
        let now = now_iso();
        let result = conn.execute(
            "INSERT INTO avatar_studio_save
             (item_id, body_type, unity_asset_id, source_filename, source_hash, thumbnail,
              moderation_image, configuration, description, update_current, created_at)
             VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9, ?10, ?11)",
            params![
                item_id,
                body_type,
                unity_id,
                source_filename,
                source_hash,
                thumbnail_name,
                moderation_image,
                configuration,
                description,
                if update_current { 1 } else { 0 },
                now
            ],
        );
        if let Err(err) = result {
            return internal(format!("could not save revision: {err}"));
        }
        let id = conn.last_insert_rowid();
        if update_current && accessibility == 0 {
            let _ = publish_save_sync(&conn, &item_id, id);
        }
        id
    };
    low_ok(json!(saved_id))
}

async fn publish_save(
    State(state): State<AppState>,
    headers: HeaderMap,
    Path((id, save_id)): Path<(String, String)>,
) -> Response {
    let Ok(claims) = require_claims(&state, &headers) else {
        return StatusCode::UNAUTHORIZED.into_response();
    };
    let Some(account_id) = claims.account_id() else {
        return StatusCode::UNAUTHORIZED.into_response();
    };
    let Ok(save_id) = save_id.parse::<i64>() else {
        return low_fail(StatusCode::BAD_REQUEST, "Invalid save id.");
    };
    if let Err(resp) = ensure_schema(&state).await {
        return resp;
    }
    let conn = state.db.lock().await;
    let Some(item) = get_item_case_sync(&conn, &id).ok().flatten() else {
        return StatusCode::NOT_FOUND.into_response();
    };
    let creator = item
        .get("CreatorAccountId")
        .and_then(Value::as_i64)
        .unwrap_or(0);
    let outfit = item
        .get("OutfitType")
        .and_then(Value::as_i64)
        .unwrap_or(OUTFIT_TYPE_CUSTOM_SHIRT);
    if (creator != account_id && !claims.is_staff())
        || !avatar_allowed(&conn, &claims, account_id, outfit)
    {
        return StatusCode::FORBIDDEN.into_response();
    }
    let item_id = item_id_of(&item);
    let Some(save) = get_save_sync(&conn, &item_id, save_id).ok().flatten() else {
        return low_fail(StatusCode::BAD_REQUEST, "Save has not completed a build.");
    };
    if outfit == 1000 {
        if let Some(room_id) = json_config_room(&save.configuration) {
            if !can_manage_room(&conn, &claims, account_id, room_id) {
                return low_fail(
                    StatusCode::FORBIDDEN,
                    "Badge room is not managed by this account.",
                );
            }
        }
    }
    match publish_save_sync(&conn, &item_id, save_id) {
        Ok(true) => low_ok(Value::Null),
        Ok(false) => low_fail(StatusCode::BAD_REQUEST, "Save has not completed a build."),
        Err(e) => internal(format!("could not publish save: {e}")),
    }
}

async fn itemsets_get(State(state): State<AppState>, headers: HeaderMap) -> Response {
    let Ok(claims) = require_claims(&state, &headers) else {
        return StatusCode::UNAUTHORIZED.into_response();
    };
    let Some(account_id) = claims.account_id() else {
        return StatusCode::UNAUTHORIZED.into_response();
    };
    let _ = account_id;
    low_ok(json!([]))
}

async fn itemsets_fail() -> Response {
    low_fail(StatusCode::BAD_REQUEST, "Item sets are not available.")
}

/// A finished bundle upload: one item, one save per body type, published on upload.
pub async fn upload_avatar_item(
    State(state): State<AppState>,
    headers: HeaderMap,
    req: Request,
) -> Response {
    let Ok(claims) = require_claims(&state, &headers) else {
        return low_fail(StatusCode::UNAUTHORIZED, "Sign in to upload.");
    };
    let Some(account_id) = claims.account_id() else {
        return low_fail(StatusCode::UNAUTHORIZED, "Sign in to upload.");
    };
    if let Err(resp) = ensure_schema(&state).await {
        return resp;
    }
    let length = headers
        .get(header::CONTENT_LENGTH)
        .and_then(|v| v.to_str().ok())
        .and_then(|v| v.parse::<usize>().ok())
        .unwrap_or(0);
    if length > 95 * 1024 * 1024 {
        return low_fail(StatusCode::PAYLOAD_TOO_LARGE, "That upload is too large.");
    }
    let (fields, mut files) = match read_multipart(&state, req).await {
        Ok(v) => v,
        Err(e) => return low_fail(StatusCode::BAD_REQUEST, &e),
    };
    let slot = fields
        .get("outfittype")
        .and_then(|v| v.trim().parse::<i64>().ok())
        .unwrap_or(0);
    if !valid_slot(slot) || slot == 1000 {
        return low_fail(
            StatusCode::BAD_REQUEST,
            "Choose a supported avatar item type.",
        );
    }
    {
        let conn = state.db.lock().await;
        if !avatar_allowed(&conn, &claims, account_id, slot) {
            return low_fail(
                StatusCode::FORBIDDEN,
                "You do not have permission to upload this kind of avatar item.",
            );
        }
    }
    let name = fields
        .get("name")
        .map(|s| s.trim().to_string())
        .unwrap_or_default();
    if name.is_empty() || name.len() > 128 {
        return low_fail(
            StatusCode::BAD_REQUEST,
            "Give the item a name (128 characters max).",
        );
    }
    let description = fields.get("description").cloned().unwrap_or_default();
    if description.len() > 4000 {
        return low_fail(StatusCode::BAD_REQUEST, "The description is too long.");
    }
    let price = fields
        .get("price")
        .filter(|s| !s.trim().is_empty())
        .and_then(|s| s.trim().parse::<i64>().ok())
        .unwrap_or(0);
    if !(0..=MAX_PLAYER_ITEM_PRICE).contains(&price) {
        return low_fail(
            StatusCode::BAD_REQUEST,
            &format!("The price must be a whole number from 0 to {MAX_PLAYER_ITEM_PRICE}."),
        );
    }
    let bundle_fields = [
        ("windowsmain", 0i64, "main", 5i64),
        ("windowsmaterial", 0, "material", 6),
        ("androidmain", 2, "main", 5),
        ("androidmaterial", 2, "material", 6),
    ];
    struct Variant {
        body_type: i64,
        thumb_ext: &'static str,
        thumb_ct: &'static str,
        thumb_bytes: Vec<u8>,
        bundles: Vec<(Vec<u8>, i64, &'static str, i64)>,
    }
    let mut variants: Vec<Variant> = Vec::new();
    let mut used_body_types = HashSet::new();
    for index in 0..5 {
        let Some(raw_type) = fields.get(&format!("v{index}_bodytype")) else {
            continue;
        };
        let label = format!("Body type set {}", variants.len() + 1);
        let body_type = match raw_type.trim().parse::<i64>() {
            Ok(v) if (0..=4).contains(&v) => v,
            _ => {
                return low_fail(
                    StatusCode::BAD_REQUEST,
                    &format!("{label}: unknown body type."),
                );
            }
        };
        if !used_body_types.insert(body_type) {
            return low_fail(
                StatusCode::BAD_REQUEST,
                &format!("Body type {body_type} is listed twice."),
            );
        }
        let Some(thumbnail) = files.remove(&format!("v{index}_thumbnail")) else {
            return low_fail(
                StatusCode::BAD_REQUEST,
                &format!("{label}: a thumbnail image is required."),
            );
        };
        if thumbnail.bytes.is_empty() {
            return low_fail(
                StatusCode::BAD_REQUEST,
                &format!("{label}: a thumbnail image is required."),
            );
        }
        if thumbnail.bytes.len() > MAX_THUMBNAIL_BYTES {
            return low_fail(
                StatusCode::PAYLOAD_TOO_LARGE,
                &format!("{label}: the thumbnail is too large."),
            );
        }
        let Some((thumb_ext, thumb_ct)) = sniff_image(&thumbnail.bytes) else {
            return low_fail(
                StatusCode::BAD_REQUEST,
                &format!("{label}: the thumbnail must be a PNG or JPEG image."),
            );
        };
        let mut bundles = Vec::new();
        for (field, target, kind, version) in bundle_fields {
            let key = format!("v{index}_{field}");
            let Some(file) = files.remove(&key) else {
                return low_fail(
                    StatusCode::BAD_REQUEST,
                    &format!(
                        "{label}: missing {field}. A Windows and an Android pair are required."
                    ),
                );
            };
            if file.bytes.is_empty() {
                return low_fail(
                    StatusCode::BAD_REQUEST,
                    &format!(
                        "{label}: missing {field}. A Windows and an Android pair are required."
                    ),
                );
            }
            if file.bytes.len() > MAX_BUNDLE_BYTES {
                return low_fail(
                    StatusCode::PAYLOAD_TOO_LARGE,
                    &format!("{label}: {field} is too large."),
                );
            }
            if !file.bytes.starts_with(b"UnityFS\0") {
                return low_fail(
                    StatusCode::BAD_REQUEST,
                    &format!("{label}: {field} is not a Unity asset bundle."),
                );
            }
            bundles.push((file.bytes, target, kind, version));
        }
        variants.push(Variant {
            body_type,
            thumb_ext,
            thumb_ct,
            thumb_bytes: thumbnail.bytes,
            bundles,
        });
    }
    if variants.is_empty() {
        return low_fail(StatusCode::BAD_REQUEST, "Add at least one body type set.");
    }

    let item_id = Uuid::new_v4().to_string();
    let now = now_iso();
    let item = json!({
        "CustomAvatarItemId": item_id,
        "CreatorAccountId": account_id,
        "Name": name,
        "Description": description,
        "Price": price,
        "Accessibility": 1,
        "ForceCannotPublish": false,
        "IsFeatured": false,
        "IsRecRoomApproved": false,
        "BaseAvatarItemId": null,
        "BaseAvatarItemColor": null,
        "DesignFilename": null,
        "ThumbnailImageFilename": null,
        "CreatedAt": now,
        "ModifiedAt": now,
        "PreviewOrientation": 0,
        "RankingContext": null,
        "OutfitType": slot,
        "CurrentSaves": [],
        "Tags": [],
        "IsStudioAuthored": true,
        "CustomBadgeMetadata": null,
        "RankedEntityId": item_id,
        "PurchaseInfo": null,
        "PurchaseCurrencyType": TOKENS_CURRENCY_TYPE
    });
    let mut prepared: Vec<(
        i64,
        String,
        String,
        Vec<(String, i64, i64, String, String, String)>,
    )> = Vec::new();
    for variant in variants {
        let unity_asset_id = Uuid::new_v4().to_string();
        let upload_id = Uuid::new_v4().to_string();
        let mut rows = Vec::new();
        for (bytes, target, kind, version) in variant.bundles {
            let prefix = if target == 2 { "quest/" } else { "" };
            let filename = format!(
                "{prefix}studio-avatar/{item_id}/{unity_asset_id}/{upload_id}.{kind}.assetbundle"
            );
            let key = format!("avatar/{filename}");
            if let Err(err) = store_file(&state, &key, "application/octet-stream", &bytes).await {
                return low_fail(
                    StatusCode::BAD_REQUEST,
                    &format!("The upload failed: {err}"),
                );
            }
            let hash = base64_sha256(&bytes);
            rows.push((
                unity_asset_id.clone(),
                target,
                version,
                kind.to_string(),
                filename,
                hash,
            ));
        }
        let thumb_name = format!(
            "studio-avatar-{item_id}-{}.{}",
            variant.body_type, variant.thumb_ext
        );
        let thumb_key = format!("image/{thumb_name}");
        if let Err(err) =
            store_file(&state, &thumb_key, variant.thumb_ct, &variant.thumb_bytes).await
        {
            return low_fail(
                StatusCode::BAD_REQUEST,
                &format!("The upload failed: {err}"),
            );
        }
        let config = json!({ "v": 1, "d": { "n": name, "o": slot } }).to_string();
        prepared.push((variant.body_type, unity_asset_id, thumb_name, {
            let _ = config;
            rows
        }));
    }
    let conn = state.db.lock().await;
    if let Err(err) = insert_item_sync(&conn, &item) {
        return internal(format!("could not save item: {err}"));
    }
    let mut typo = false;
    let _ = &mut typo;
    for (body_type, unity_asset_id, thumb_name, rows) in prepared {
        for (asset_id, target, version, kind, filename, hash) in rows {
            if let Err(err) = conn.execute(
                "INSERT INTO unity_asset
                 (unity_asset_id, target, version, kind, filename, hash)
                 VALUES (?1, ?2, ?3, ?4, ?5, ?6)",
                params![asset_id, target, version, kind, filename, hash],
            ) {
                return internal(format!("could not save asset: {err}"));
            }
        }
        let config = json!({ "v": 1, "d": { "n": name, "o": slot } }).to_string();
        let created = now_iso();
        if let Err(err) = conn.execute(
            "INSERT INTO avatar_studio_save
             (item_id, body_type, unity_asset_id, source_filename, source_hash, thumbnail,
              moderation_image, configuration, description, update_current, created_at)
             VALUES (?1, ?2, ?3, 'web-upload', '', ?4, NULL, ?5, 'Uploaded from the website', 0, ?6)",
            params![
                item_id,
                body_type,
                unity_asset_id,
                thumb_name,
                config,
                created
            ],
        ) {
            return internal(format!("could not save revision: {err}"));
        }
        let save_id = conn.last_insert_rowid();
        let _ = publish_save_sync(&conn, &item_id, save_id);
    }
    low_ok(json!({ "customAvatarItemId": item_id }))
}

pub fn router() -> Router<AppState> {
    Router::new()
        .route("/api/customAvatarItems/v1", post(create_item))
        .route("/api/customAvatarItems/firstParty", post(create_item))
        .route(
            "/api/customAvatarItems/v1/isCreationAllowedForAccount",
            get(creation_allowed),
        )
        .route(
            "/api/customAvatarItems/v1/isCreationEnabled",
            get(creation_enabled),
        )
        .route(
            "/api/customAvatarItems/v1/isRenderingEnabled",
            get(rendering_enabled),
        )
        .route(
            "/api/customAvatarItems/v1/minPriceForPublicItem",
            get(min_price),
        )
        .route("/api/customAvatarItems/v1/me", get(my_items))
        .route("/api/customAvatarItems/v1/featured", get(featured_items))
        .route("/api/customAvatarItems/v1/hot", get(hot_items))
        .route("/api/customAvatarItems/v1/search", get(search_items))
        .route("/api/customAvatarItems/v1/bulk", post(bulk_items))
        .route(
            "/api/customAvatarItems/v1/itemsets",
            get(itemsets_get).post(itemsets_fail),
        )
        .route(
            "/api/customAvatarItems/v1/{id}",
            get(get_item).put(update_item).delete(delete_item),
        )
        .route(
            "/api/customAvatarItems/{id}/saves",
            get(list_saves).post(create_save),
        )
        .route(
            "/api/customAvatarItems/{id}/saves/{save_id}/publish",
            post(publish_save),
        )
        .route(
            "/api/customAvatarItems/v2/fromCreator/{account_id}",
            get(from_creator),
        )
}

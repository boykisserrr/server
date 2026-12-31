use std::collections::HashSet;

use axum::{
    Router,
    body::Bytes,
    extract::{Path, State},
    http::{HeaderMap, StatusCode, Uri},
    response::IntoResponse,
    routing::{get, post, put},
};
use rusqlite::{Connection, OptionalExtension, params};
use serde_json::{Value, json};

use crate::{
    auth::{
        GAME_VERSION, TokenClaims, load_account, load_account_sync, optional_claims,
        require_claims, sign_jwt,
    },
    error::{ApiError, ApiResult},
    state::AppState,
    util::{form_all, now_iso, now_secs, ok, parse_form_like, query_get, query_pairs},
};

const PRESENCE_TTL_SECONDS: i64 = 900;
const PRESENCE_REFRESH_THRESHOLD: i64 = 300;
const INSTANCE_ID_BASE: i64 = 1_000_000;
const EMPTY_GUID: &str = "00000000-0000-0000-0000-000000000000";

const DORM_SCENE: &str = "76d98498-60a1-430c-ab76-b54a29b7a163";
const RECCENTER_SCENE: &str = "cbad71af-0831-44d8-b8ef-69edafa841f6";
const ORIENTATION_SCENE: &str = "c79709d8-a31b-48aa-9eb8-cc31ba9505e8";

const QOS_REGIONS: &[(&str, &str)] = &[
    ("us-west1", "34.169.254.144:50000"),
    ("europe-west1", "35.205.141.119:50000"),
    ("asia-northeast1", "35.200.67.228:50000"),
    ("us-east1", "34.73.244.122:50000"),
    ("us-central1", "34.69.179.51:50000"),
    ("northamerica-northeast1", "34.152.4.100:50000"),
];

fn field(fields: &[(String, String)], name: &str) -> Option<String> {
    fields
        .iter()
        .find(|(k, _)| k.eq_ignore_ascii_case(name))
        .map(|(_, v)| v.clone())
}

fn field_int(fields: &[(String, String)], name: &str) -> Option<i64> {
    field(fields, name).and_then(|v| v.trim().parse().ok())
}

fn field_bool(fields: &[(String, String)], name: &str) -> Option<bool> {
    let value = field(fields, name)?;
    parse_bool(&value)
}

fn parse_bool(value: &str) -> Option<bool> {
    match value.trim().to_ascii_lowercase().as_str() {
        "true" | "1" | "yes" | "on" => Some(true),
        "false" | "0" | "no" | "off" => Some(false),
        _ => None,
    }
}

fn parse_body(headers: &HeaderMap, body: &Bytes) -> Result<Vec<(String, String)>, ApiError> {
    parse_form_like(
        headers
            .get(axum::http::header::CONTENT_TYPE)
            .and_then(|v| v.to_str().ok()),
        body,
    )
}

fn caller_version(claims: Option<&TokenClaims>) -> Option<String> {
    claims.map(|c| c.version.clone()).filter(|v| !v.is_empty())
}

fn caller_build(claims: Option<&TokenClaims>) -> String {
    claims
        .map(TokenClaims::build)
        .filter(|v| !v.is_empty())
        .unwrap_or_else(|| GAME_VERSION.to_string())
}

fn build_of_version(version: &str) -> String {
    let build = version.split('.').next().unwrap_or("");
    if build.is_empty() {
        GAME_VERSION.to_string()
    } else {
        build.to_string()
    }
}

fn photon_region() -> String {
    std::env::var("RECFLARE_PHOTON_REGION")
        .or_else(|_| std::env::var("PHOTON_REGION"))
        .ok()
        .map(|v| v.trim().to_string())
        .filter(|v| !v.is_empty())
        .unwrap_or_else(|| "us".into())
}

fn var_or(value: &str, fallback: &str) -> String {
    let trimmed = value.trim();
    if trimmed.is_empty() {
        fallback.to_string()
    } else {
        trimmed.to_string()
    }
}

fn tachyon_pool(host_ports: &str, prefix: &str) -> Vec<(String, String)> {
    host_ports
        .split(',')
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .enumerate()
        .map(|(i, host_port)| (host_port.to_string(), format!("{prefix}{}", i + 1)))
        .collect()
}

fn tachyon_server_for(
    pool: &[(String, String)],
    room_instance_id: i64,
    event_id: i64,
) -> (String, String) {
    if pool.is_empty() || room_instance_id <= 0 {
        return (String::new(), String::new());
    }
    let key = if event_id > 0 {
        event_id
    } else {
        room_instance_id
    };
    let idx = (key.unsigned_abs() as usize) % pool.len();
    pool[idx].clone()
}

fn unauthorized() -> ApiError {
    ApiError::unauthorized()
}

// ---------------------------------------------------------------------------
// Presence helpers
// ---------------------------------------------------------------------------

fn load_presence(conn: &Connection, account_id: i64) -> rusqlite::Result<Option<Value>> {
    let data: Option<String> = conn
        .query_row(
            "SELECT data FROM presence WHERE account_id = ?1",
            params![account_id],
            |row| row.get(0),
        )
        .optional()?;
    let Some(data) = data else { return Ok(None) };
    let Ok(value) = serde_json::from_str::<Value>(&data) else {
        return Ok(None);
    };
    let expires_at = value.get("expiresAt").and_then(Value::as_i64).unwrap_or(0);
    if expires_at <= now_secs() {
        let _ = conn.execute(
            "DELETE FROM presence WHERE account_id = ?1",
            params![account_id],
        );
        return Ok(None);
    }
    Ok(Some(value))
}

fn save_presence(conn: &Connection, presence: &Value) -> rusqlite::Result<()> {
    let Some(account_id) = presence.get("accountId").and_then(Value::as_i64) else {
        return Ok(());
    };
    conn.execute(
        "INSERT INTO presence (account_id, data) VALUES (?1, ?2)
         ON CONFLICT(account_id) DO UPDATE SET data = excluded.data",
        params![account_id, presence.to_string()],
    )?;
    Ok(())
}

fn delete_presence(conn: &Connection, account_id: i64) -> rusqlite::Result<()> {
    conn.execute(
        "DELETE FROM presence WHERE account_id = ?1",
        params![account_id],
    )?;
    Ok(())
}

fn room_instance_id_of(presence: &Value) -> Option<i64> {
    presence
        .get("roomInstance")
        .and_then(|ri| ri.get("roomInstanceId"))
        .and_then(Value::as_i64)
}

fn count_presence_in_instance(conn: &Connection, instance_id: i64) -> rusqlite::Result<i64> {
    let now = now_secs();
    let mut stmt = conn.prepare("SELECT data FROM presence")?;
    let rows = stmt.query_map([], |row| row.get::<_, String>(0))?;
    let mut count = 0;
    for row in rows {
        let Ok(value) = serde_json::from_str::<Value>(&row?) else {
            continue;
        };
        let expires = value.get("expiresAt").and_then(Value::as_i64).unwrap_or(0);
        if expires > now && room_instance_id_of(&value) == Some(instance_id) {
            count += 1;
        }
    }
    Ok(count)
}

fn player_payload(
    player_id: i64,
    presence: Option<&Value>,
    caller_version: Option<&str>,
    batch: bool,
) -> Value {
    let app_version = presence
        .and_then(|p| p.get("appVersion"))
        .and_then(Value::as_str)
        .filter(|v| !v.is_empty())
        .or(caller_version)
        .filter(|v| !v.is_empty())
        .unwrap_or(GAME_VERSION);
    let mut value = json!({
        "appVersion": app_version,
        "deviceClass": presence.and_then(|p| p.get("deviceClass")).and_then(Value::as_i64).unwrap_or(0),
        "errorCode": 0,
        "isOnline": presence.is_some(),
        "playerId": player_id,
        "roomInstance": presence.and_then(|p| p.get("roomInstance")).cloned().unwrap_or(Value::Null),
        "statusVisibility": presence.and_then(|p| p.get("statusVisibility")).and_then(Value::as_i64).unwrap_or(0),
        "vrMovementMode": presence.and_then(|p| p.get("vrMovementMode")).and_then(Value::as_i64).unwrap_or(1),
        "platform": presence.and_then(|p| p.get("platform")).and_then(Value::as_i64).unwrap_or(0),
        "photonAuthToken": null,
        "photonRealtimeAppId": null,
        "photonVoiceAppId": null,
        "photonChatAppId": null,
        "photonRegion": null,
        "photonRoomId": null,
        "voiceConnectionInfo": null,
        "voiceServerId": null,
        "experiments": null,
    });
    if let Some(song) = presence
        .and_then(|p| p.get("nowPlaying"))
        .filter(|v| v.is_object())
    {
        value
            .as_object_mut()
            .expect("object")
            .insert("nowPlaying".into(), song.clone());
    }
    if batch {
        let obj = value.as_object_mut().expect("object");
        obj.insert("hasAntiCheat".into(), json!(false));
        obj.insert("hasMakerPen".into(), json!(false));
    }
    value
}

fn default_player_payload() -> Value {
    let mut payload = player_payload(1, None, None, true);
    payload
        .as_object_mut()
        .expect("object")
        .insert("isOnline".into(), json!(true));
    payload
}

fn presence_room(instance: &Value) -> Value {
    instance.clone()
}

// ---------------------------------------------------------------------------
// Room and instance helpers
// ---------------------------------------------------------------------------

fn value_str<'a>(value: &'a Value, keys: &[&str]) -> Option<&'a str> {
    for key in keys {
        if let Some(s) = value.get(*key).and_then(Value::as_str) {
            if !s.is_empty() {
                return Some(s);
            }
        }
    }
    None
}

fn value_i64(value: &Value, keys: &[&str]) -> Option<i64> {
    for key in keys {
        if let Some(v) = value.get(*key) {
            if let Some(n) = v.as_i64() {
                return Some(n);
            }
            if let Some(n) = v.as_str().and_then(|s| s.parse::<i64>().ok()) {
                return Some(n);
            }
        }
    }
    None
}

fn value_bool(value: &Value, keys: &[&str]) -> Option<bool> {
    for key in keys {
        if let Some(v) = value.get(*key).and_then(Value::as_bool) {
            return Some(v);
        }
    }
    None
}

fn scene_for_name(name: &str) -> &'static str {
    let lower = name.to_ascii_lowercase();
    if lower.contains("dorm") {
        DORM_SCENE
    } else if lower.contains("orientation") {
        ORIENTATION_SCENE
    } else if lower.contains("paintball") {
        // Paintball's lobby scene, from the room import.
        "3f0f6cd0-5c9f-42b2-9c07-2a5a2a1c9f11"
    } else {
        RECCENTER_SCENE
    }
}

fn room_name(room: &Value) -> String {
    value_str(room, &["name", "Name"])
        .unwrap_or("Room")
        .to_string()
}

fn room_is_dorm(room: &Value) -> bool {
    value_bool(room, &["isDorm", "IsDorm"]).unwrap_or(false)
}

fn room_is_published(room: &Value) -> bool {
    if let Some(v) = value_bool(room, &["isPublished", "IsPublished"]) {
        return v;
    }
    // ImportRooms rooms default to published when Accessibility/PublishState are present.
    true
}

fn room_creator(room: &Value) -> Option<i64> {
    value_i64(room, &["creatorAccountId", "CreatorAccountId"])
}

fn room_subrooms(room: &Value) -> Vec<Value> {
    room.get("SubRooms")
        .or_else(|| room.get("subRooms"))
        .and_then(Value::as_array)
        .cloned()
        .unwrap_or_default()
}

#[derive(Clone, Debug)]
struct RoomInfo {
    room_id: i64,
    sub_room_id: i64,
    location: String,
    name: String,
    max_capacity: i64,
    is_dorm: bool,
    is_public: bool,
    is_published: bool,
    creator_id: i64,
    data_blob: String,
}

fn room_info(room: &Value, room_id_override: Option<i64>, requested_sub: Option<i64>) -> RoomInfo {
    let base_name = room_name(room);
    let room_id = room_id_override
        .or_else(|| value_i64(room, &["roomId", "RoomId"]))
        .unwrap_or(0);
    let is_dorm = room_is_dorm(room);
    let is_published = room_is_published(room);
    let is_public = value_bool(room, &["isPublic", "IsPublic"]).unwrap_or(true);
    let creator_id = room_creator(room).unwrap_or(1);
    let data_blob = value_str(room, &["dataBlob", "DataBlob"])
        .unwrap_or("")
        .to_string();

    let subs = room_subrooms(room);
    let chosen = if subs.is_empty() {
        None
    } else if let Some(wanted) = requested_sub {
        subs.iter()
            .find(|s| value_i64(s, &["SubRoomId", "subRoomId", "subroomId"]) == Some(wanted))
            .or_else(|| subs.first())
    } else {
        subs.first()
    };

    if let Some(sub) = chosen {
        let sub_id = value_i64(sub, &["SubRoomId", "subRoomId", "subroomId"])
            .or(requested_sub)
            .unwrap_or(room_id);
        let location = value_str(
            sub,
            &["UnitySceneId", "unitySceneId", "location", "Location"],
        )
        .map(str::to_string)
        .unwrap_or_else(|| scene_for_name(&base_name).to_string());
        let max_capacity = value_i64(sub, &["MaxPlayers", "maxPlayers", "maxCapacity"])
            .or_else(|| value_i64(room, &["maxPlayers", "MaxPlayers"]))
            .unwrap_or(8);
        let name = value_str(sub, &["Name", "name"])
            .filter(|n| !n.eq_ignore_ascii_case("home"))
            .map(str::to_string)
            .unwrap_or_else(|| base_name.clone());
        RoomInfo {
            room_id,
            sub_room_id: sub_id,
            location,
            name,
            max_capacity,
            is_dorm,
            is_public,
            is_published,
            creator_id,
            data_blob,
        }
    } else {
        let sub_id = requested_sub.unwrap_or(room_id);
        let location = value_str(
            room,
            &[
                "unitySceneId",
                "location",
                "UnitySceneId",
                "Location",
                "sceneId",
            ],
        )
        .map(str::to_string)
        .unwrap_or_else(|| scene_for_name(&base_name).to_string());
        let max_capacity =
            value_i64(room, &["maxPlayers", "MaxPlayers", "maxCapacity"]).unwrap_or(8);
        RoomInfo {
            room_id,
            sub_room_id: sub_id,
            location,
            name: base_name,
            max_capacity,
            is_dorm,
            is_public,
            is_published,
            creator_id,
            data_blob,
        }
    }
}

fn find_room(conn: &Connection, key: &str) -> rusqlite::Result<Option<Value>> {
    let key = key.trim();
    if let Ok(id) = key.parse::<i64>() {
        let data: Option<String> = conn
            .query_row(
                "SELECT data FROM rooms WHERE room_id = ?1",
                params![id],
                |row| row.get(0),
            )
            .optional()?;
        return Ok(data.and_then(|d| serde_json::from_str(&d).ok()));
    }
    let wanted = key.trim_start_matches('^').trim().to_ascii_lowercase();
    let mut stmt = conn.prepare("SELECT data FROM rooms ORDER BY room_id")?;
    let rows = stmt.query_map([], |row| row.get::<_, String>(0))?;
    for row in rows {
        let Ok(room) = serde_json::from_str::<Value>(&row?) else {
            continue;
        };
        if room_name(&room)
            .trim_start_matches('^')
            .to_ascii_lowercase()
            == wanted
        {
            return Ok(Some(room));
        }
    }
    Ok(None)
}

fn account_username(conn: &Connection, account_id: i64) -> String {
    load_account_sync(conn, account_id)
        .ok()
        .flatten()
        .map(|a| a.username)
        .unwrap_or_else(|| format!("Player{account_id}"))
}

fn can_manage_dorm(room: &Value, account_id: i64) -> bool {
    if room_creator(room) == Some(account_id) {
        return true;
    }
    room.get("Roles")
        .and_then(Value::as_array)
        .map(|roles| {
            roles.iter().any(|role| {
                value_i64(role, &["AccountId", "accountId"]) == Some(account_id)
                    && matches!(value_i64(role, &["Role", "role"]), Some(30) | Some(255))
            })
        })
        .unwrap_or(false)
}

fn ensure_player_dorm(conn: &Connection, account_id: i64) -> rusqlite::Result<RoomInfo> {
    // Use the dorm picked through rooms `PUT /dormroom/me` while it is still valid.
    let picked: Option<String> = conn
        .query_row(
            "SELECT value FROM player_settings WHERE account_id = ?1 AND key = 'dormRoomId'",
            params![account_id],
            |row| row.get(0),
        )
        .optional()?;
    if let Some(raw) = picked {
        if let Ok(room_id) = raw.trim().parse::<i64>() {
            let data: Option<String> = conn
                .query_row(
                    "SELECT data FROM rooms WHERE room_id = ?1",
                    params![room_id],
                    |row| row.get(0),
                )
                .optional()?;
            if let Some(room) = data.and_then(|d| serde_json::from_str::<Value>(&d).ok()) {
                if room_is_dorm(&room) && can_manage_dorm(&room, account_id) {
                    let mut info = room_info(&room, Some(room_id), None);
                    info.is_dorm = true;
                    info.is_public = false;
                    return Ok(info);
                }
            }
        }
    }

    // Otherwise use the player's oldest dorm room, created by rooms on first access.
    let mut stmt = conn.prepare("SELECT room_id, data FROM rooms ORDER BY room_id ASC")?;
    let rows = stmt.query_map([], |row| {
        Ok((row.get::<_, i64>(0)?, row.get::<_, String>(1)?))
    })?;
    for row in rows {
        let (room_id, data) = row?;
        let Ok(room) = serde_json::from_str::<Value>(&data) else {
            continue;
        };
        if room_is_dorm(&room) && room_creator(&room) == Some(account_id) {
            let mut info = room_info(&room, Some(room_id), None);
            info.is_dorm = true;
            info.is_public = false;
            return Ok(info);
        }
    }

    // No dorm yet: provision one in the same shape rooms serves.
    let dorm_id: i64 = conn.query_row(
        "SELECT COALESCE(MAX(room_id), 1) + 1 FROM rooms",
        [],
        |row| row.get(0),
    )?;
    let dorm_id = dorm_id.max(5);
    let sub_id: i64 = conn.query_row(
        "SELECT COALESCE(MAX(subroom_id), 0) + 1 FROM subrooms",
        [],
        |row| row.get(0),
    )?;
    let sub_id = sub_id.max(dorm_id.saturating_mul(100).saturating_add(1));
    let username = account_username(conn, account_id);
    let name = format!("@{username}'s Dorm");
    let now = now_iso();
    let room = json!({
        "RoomId": dorm_id,
        "Name": name,
        "Description": "Your personal dorm room.",
        "ImageName": "DormRoom",
        "CreatorAccountId": account_id,
        "Accessibility": 0,
        "PublishState": 2,
        "IsDorm": true,
        "IsRRO": false,
        "CreatedAt": now,
        "PublishedAt": now,
        "MaxPlayers": 8,
        "SubRooms": [{
            "SubRoomId": sub_id,
            "RoomId": dorm_id,
            "Name": "Home",
            "UnitySceneId": DORM_SCENE,
            "MaxPlayers": 8,
            "Accessibility": 1,
            "CreatorAccountId": account_id
        }],
        "Tags": [],
        "Roles": [{ "AccountId": account_id, "Role": 255, "LastChangedByAccountId": Value::Null, "InvitedRole": 0 }],
        "Stats": { "CheerCount": 0, "FavoriteCount": 0, "VisitorCount": 0, "VisitCount": 0 }
    });
    conn.execute(
        "INSERT INTO rooms (room_id, data) VALUES (?1, ?2)",
        params![dorm_id, room.to_string()],
    )?;
    conn.execute(
        "INSERT INTO player_settings (account_id, key, value) VALUES (?1, 'dormRoomId', ?2)
         ON CONFLICT(account_id, key) DO UPDATE SET value = excluded.value",
        params![account_id, dorm_id.to_string()],
    )?;

    Ok(RoomInfo {
        room_id: dorm_id,
        sub_room_id: sub_id,
        location: DORM_SCENE.into(),
        name,
        max_capacity: 8,
        is_dorm: true,
        is_public: false,
        is_published: true,
        creator_id: account_id,
        data_blob: String::new(),
    })
}

fn v1_instance_dto(stored: &Value) -> Value {
    json!({
        "roomInstanceId": stored.get("roomInstanceId").and_then(Value::as_i64).unwrap_or(0),
        "roomId": stored.get("roomId").and_then(Value::as_i64).unwrap_or(0),
        "subRoomId": stored.get("subRoomId").and_then(Value::as_i64).unwrap_or(0),
        "roomInstanceType": stored.get("roomInstanceType").and_then(Value::as_i64).unwrap_or(0),
        "location": stored.get("location").and_then(Value::as_str).unwrap_or(""),
        "dataBlob": stored.get("dataBlob").and_then(Value::as_str).unwrap_or(""),
        "eventId": stored.get("eventId").and_then(Value::as_i64).unwrap_or(0),
        "clubId": stored.get("clubId").and_then(Value::as_i64).unwrap_or(0),
        "roomCode": stored.get("roomCode").and_then(Value::as_str).unwrap_or(""),
        "photonRegion": stored.get("photonRegion").and_then(Value::as_str).unwrap_or("us"),
        "photonRegionId": stored.get("photonRegionId").and_then(Value::as_str).unwrap_or("us"),
        "photonRoomId": stored.get("photonRoomId").and_then(Value::as_str).unwrap_or(""),
        "name": stored.get("name").and_then(Value::as_str).unwrap_or(""),
        "maxCapacity": stored.get("maxCapacity").and_then(Value::as_i64).unwrap_or(0),
        "isFull": stored.get("isFull").and_then(Value::as_bool).unwrap_or(false),
        "isPrivate": stored.get("isPrivate").and_then(Value::as_bool).unwrap_or(false),
        "isInProgress": stored.get("isInProgress").and_then(Value::as_bool).unwrap_or(false),
        "EncryptVoiceChat": stored.get("EncryptVoiceChat").and_then(Value::as_bool).unwrap_or(false),
        "matchmakingPolicy": stored.get("matchmakingPolicy").and_then(Value::as_i64).unwrap_or(0),
        "createdAt": stored.get("createdAt").and_then(Value::as_str).unwrap_or(""),
    })
}

fn v2_instance_dto(stored: &Value) -> Value {
    let dto = v1_instance_dto(stored);
    let get = |key: &str| dto.get(key).cloned().unwrap_or(Value::Null);
    json!({
        "RoomInstanceId": get("roomInstanceId"),
        "RoomId": get("roomId"),
        "SubRoomId": get("subRoomId"),
        "Location": get("location"),
        "EventId": get("eventId"),
        "ClubId": get("clubId"),
        "RoomCode": get("roomCode"),
        "Name": get("name"),
        "MaxCapacity": get("maxCapacity"),
        "IsFull": get("isFull"),
        "IsPrivate": get("isPrivate"),
        "IsInProgress": get("isInProgress"),
        "EncryptVoiceChat": get("EncryptVoiceChat"),
        "RoomInstanceType": get("roomInstanceType"),
        "MatchmakingPolicy": stored.get("matchmakingPolicy").and_then(Value::as_i64).unwrap_or(0),
    })
}

fn load_instance(conn: &Connection, id: i64) -> rusqlite::Result<Option<Value>> {
    let data: Option<String> = conn
        .query_row(
            "SELECT data FROM room_instances WHERE room_instance_id = ?1",
            params![id],
            |row| row.get(0),
        )
        .optional()?;
    Ok(data.and_then(|d| serde_json::from_str::<Value>(&d).ok()))
}

fn save_instance(conn: &Connection, instance: &Value) -> rusqlite::Result<()> {
    let id = instance
        .get("roomInstanceId")
        .and_then(Value::as_i64)
        .unwrap_or(0);
    let room_id = instance.get("roomId").and_then(Value::as_i64).unwrap_or(0);
    let sub_id = instance
        .get("subRoomId")
        .and_then(Value::as_i64)
        .unwrap_or(0);
    conn.execute(
        "INSERT INTO room_instances (room_instance_id, room_id, subroom_id, data) VALUES (?1, ?2, ?3, ?4)
         ON CONFLICT(room_instance_id) DO UPDATE SET room_id = excluded.room_id,
             subroom_id = excluded.subroom_id, data = excluded.data",
        params![id, room_id, sub_id, instance.to_string()],
    )?;
    Ok(())
}

fn refresh_instance_fullness(conn: &Connection, instance_id: i64) -> rusqlite::Result<()> {
    if instance_id <= 0 {
        return Ok(());
    }
    let Some(mut instance) = load_instance(conn, instance_id)? else {
        return Ok(());
    };
    let max_capacity = instance
        .get("maxCapacity")
        .and_then(Value::as_i64)
        .unwrap_or(0);
    let players = count_presence_in_instance(conn, instance_id)?;
    let is_full = max_capacity > 0 && players >= max_capacity;
    let obj = instance.as_object_mut().expect("instance object");
    obj.insert("isFull".into(), json!(is_full));
    save_instance(conn, &instance)?;
    // Reflect the new fullness in live presence rows so a heartbeat sees it.
    let mut stmt = conn.prepare("SELECT account_id, data FROM presence")?;
    let rows: Vec<(i64, String)> = stmt
        .query_map([], |row| Ok((row.get(0)?, row.get(1)?)))?
        .collect::<Result<_, _>>()?;
    for (account_id, data) in rows {
        let Ok(mut presence) = serde_json::from_str::<Value>(&data) else {
            continue;
        };
        let Some(ri) = presence
            .get_mut("roomInstance")
            .and_then(Value::as_object_mut)
        else {
            continue;
        };
        if ri.get("roomInstanceId").and_then(Value::as_i64) == Some(instance_id) {
            ri.insert("isFull".into(), json!(is_full));
            let _ = conn.execute(
                "UPDATE presence SET data = ?1 WHERE account_id = ?2",
                params![presence.to_string(), account_id],
            );
        }
    }
    Ok(())
}

fn existing_joinable_instance(
    conn: &Connection,
    info: &RoomInfo,
    build: &str,
    join_in_progress: bool,
    exclude_id: Option<i64>,
) -> rusqlite::Result<Option<Value>> {
    let mut stmt = conn.prepare(
        "SELECT data FROM room_instances WHERE room_id = ?1 ORDER BY room_instance_id ASC",
    )?;
    let rows = stmt.query_map(params![info.room_id], |row| row.get::<_, String>(0))?;
    let now = now_secs();
    let mut candidates: Vec<(i64, i64, i64, Value)> = Vec::new();
    for row in rows {
        let Ok(instance) = serde_json::from_str::<Value>(&row?) else {
            continue;
        };
        let id = instance
            .get("roomInstanceId")
            .and_then(Value::as_i64)
            .unwrap_or(0);
        if id <= 0 || exclude_id == Some(id) {
            continue;
        }
        if instance.get("roomId").and_then(Value::as_i64) != Some(info.room_id) {
            continue;
        }
        if instance.get("subRoomId").and_then(Value::as_i64) != Some(info.sub_room_id) {
            continue;
        }
        if instance
            .get("isPrivate")
            .and_then(Value::as_bool)
            .unwrap_or(false)
            || instance
                .get("isFull")
                .and_then(Value::as_bool)
                .unwrap_or(false)
            || instance
                .get("joinDisabled")
                .and_then(Value::as_bool)
                .unwrap_or(false)
        {
            continue;
        }
        if instance
            .get("matchmakingPolicy")
            .and_then(Value::as_i64)
            .unwrap_or(0)
            == 2
        {
            continue;
        }
        if instance.get("eventId").and_then(Value::as_i64).unwrap_or(0) != 0 {
            continue;
        }
        if instance
            .get("isInProgress")
            .and_then(Value::as_bool)
            .unwrap_or(false)
            && !join_in_progress
        {
            continue;
        }
        let version = instance
            .get("gameVersion")
            .and_then(Value::as_str)
            .unwrap_or("");
        if build_of_version(version) != build {
            continue;
        }
        if let Some(expires) = instance.get("expiresAt").and_then(Value::as_i64) {
            if expires > 0 && expires <= now {
                continue;
            }
        }
        let players = count_presence_in_instance(conn, id)?;
        let cap = instance
            .get("maxCapacity")
            .and_then(Value::as_i64)
            .unwrap_or(0);
        if cap > 0 && players >= cap {
            continue;
        }
        let policy = instance
            .get("matchmakingPolicy")
            .and_then(Value::as_i64)
            .unwrap_or(0);
        let in_progress = if instance
            .get("isInProgress")
            .and_then(Value::as_bool)
            .unwrap_or(false)
        {
            1
        } else {
            0
        };
        candidates.push((policy, -players, in_progress + id, instance));
    }
    candidates.sort_by_key(|(policy, neg_players, tie, _)| (*policy, *neg_players, *tie));
    Ok(candidates
        .into_iter()
        .next()
        .map(|(_, _, _, instance)| instance))
}

#[allow(clippy::too_many_arguments)]
fn create_instance(
    conn: &Connection,
    info: &RoomInfo,
    owner_account_id: i64,
    owner_username: &str,
    is_private: bool,
    build: &str,
    event_id: i64,
    club_id: i64,
    room_instance_type: i64,
) -> rusqlite::Result<Value> {
    let next_id: i64 = conn.query_row(
        "SELECT COALESCE(MAX(room_instance_id), ?1) + 1 FROM room_instances",
        params![INSTANCE_ID_BASE],
        |row| row.get(0),
    )?;
    let region = photon_region();
    let display_name = if info.is_dorm {
        format!("@{owner_username}'s Dorm")
    } else if info.name.starts_with('@') {
        info.name.clone()
    } else {
        format!("^{}", info.name.trim_start_matches('^'))
    };
    let stored = json!({
        "roomInstanceId": next_id,
        "ownerAccountId": owner_account_id,
        "roomId": info.room_id,
        "subRoomId": info.sub_room_id,
        "location": info.location,
        "dataBlob": info.data_blob,
        "eventId": event_id,
        "photonRegionId": region,
        "photonRoomId": uuid::Uuid::new_v4().to_string(),
        "name": display_name,
        "maxCapacity": info.max_capacity,
        "isFull": false,
        "isPrivate": is_private,
        "isInProgress": false,
        "roomCode": "",
        "roomInstanceType": room_instance_type,
        "clubId": club_id,
        "EncryptVoiceChat": false,
        "matchmakingPolicy": 0,
        "allowNewUsers": true,
        "joinDisabled": false,
        "gameVersion": build,
        "createdAt": now_iso(),
    });
    save_instance(conn, &stored)?;
    Ok(stored)
}

fn enter_room(
    conn: &Connection,
    state: &AppState,
    account_id: i64,
    instance_dto: &Value,
    caller_version: Option<&str>,
    caller_build: &str,
) -> rusqlite::Result<()> {
    let prev = load_presence(conn, account_id)?;
    let prev_instance_id = prev.as_ref().and_then(room_instance_id_of);
    let account = load_account_sync(conn, account_id).ok().flatten();
    let room_id = instance_dto
        .get("roomId")
        .and_then(Value::as_i64)
        .unwrap_or(0);
    let status_visibility = prev
        .as_ref()
        .and_then(|p| p.get("statusVisibility"))
        .and_then(Value::as_i64)
        .unwrap_or(0);
    let device_class = prev
        .as_ref()
        .and_then(|p| p.get("deviceClass"))
        .and_then(Value::as_i64)
        .unwrap_or(0);
    let vr_movement_mode = prev
        .as_ref()
        .and_then(|p| p.get("vrMovementMode"))
        .and_then(Value::as_i64)
        .unwrap_or(1);
    let platform = prev
        .as_ref()
        .and_then(|p| p.get("platform"))
        .and_then(Value::as_i64)
        .or_else(|| account.as_ref().and_then(|a| a.platform))
        .unwrap_or(0);
    let app_version = caller_version
        .filter(|v| !v.is_empty())
        .map(str::to_string)
        .or_else(|| {
            prev.as_ref()
                .and_then(|p| p.get("appVersion"))
                .and_then(Value::as_str)
                .filter(|v| !v.is_empty())
                .map(str::to_string)
        })
        .unwrap_or_else(|| GAME_VERSION.to_string());
    let mut presence = json!({
        "accountId": account_id,
        "roomInstance": presence_room(instance_dto),
        "statusVisibility": status_visibility,
        "deviceClass": device_class,
        "vrMovementMode": vr_movement_mode,
        "platform": platform,
        "appVersion": app_version,
        "callerBuild": caller_build,
        "expiresAt": now_secs() + PRESENCE_TTL_SECONDS,
    });
    let obj = presence.as_object_mut().expect("presence object");
    if let Some(prev) = &prev {
        if let Some(lock) = prev.get("loginLock") {
            obj.insert("loginLock".into(), lock.clone());
        }
        if let Some(song) = prev.get("nowPlaying") {
            obj.insert("nowPlaying".into(), song.clone());
        }
    }
    save_presence(conn, &presence)?;

    // Record the visit (dorms included; rooms may show them as recent history).
    let _ = conn.execute(
        "INSERT INTO room_visits (account_id, room_id, visited_at) VALUES (?1, ?2, ?3)
         ON CONFLICT(account_id, room_id) DO UPDATE SET visited_at = excluded.visited_at",
        params![account_id, room_id, now_secs()],
    );
    // Keep a simple visits counter inside the room blob for the rooms service.
    if let Some(mut room) = find_room(conn, &room_id.to_string())? {
        let stats = room
            .as_object_mut()
            .expect("room object")
            .entry("Stats")
            .or_insert_with(|| json!({"VisitCount": 0, "VisitorCount": 0}));
        if let Some(s) = stats.as_object_mut() {
            let count = s.get("VisitCount").and_then(Value::as_i64).unwrap_or(0) + 1;
            s.insert("VisitCount".into(), json!(count));
        }
        let _ = conn.execute(
            "UPDATE rooms SET data = ?1 WHERE room_id = ?2",
            params![room.to_string(), room_id],
        );
    }

    let new_instance_id = room_instance_id_of(instance_dto).unwrap_or(0);
    let _ = refresh_instance_fullness(conn, new_instance_id);
    if let Some(left_id) = prev_instance_id {
        if left_id != new_instance_id && left_id > 0 {
            let _ = refresh_instance_fullness(conn, left_id);
        }
    }
    let _ = state;
    Ok(())
}

fn matchmake_response(
    path: &str,
    code: i64,
    instance: Option<&Value>,
    correlation_id: &str,
) -> Value {
    let pascal = path.starts_with("/matchmake/v2/") || path.starts_with("/matchmake/invite/");
    if pascal {
        json!({
            "ErrorCode": code,
            "CorrelationId": correlation_id,
            "RoomInstance": instance.map(v2_instance_dto),
        })
    } else {
        json!({
            "errorCode": code,
            "result": code,
            "roomInstance": instance.map(v1_instance_dto),
            "correlationId": correlation_id,
        })
    }
}

fn read_correlation_id(fields: &[(String, String)]) -> String {
    field(fields, "CorrelationId")
        .filter(|v| !v.trim().is_empty() && v.trim() != "null")
        .unwrap_or_else(|| EMPTY_GUID.to_string())
}

// ---------------------------------------------------------------------------
// Player presence handlers
// ---------------------------------------------------------------------------

async fn player_login(State(state): State<AppState>, headers: HeaderMap, body: Bytes) -> ApiResult {
    let fields = parse_body(&headers, &body)?;
    let login_lock = field(&fields, "LoginLock").filter(|s| !s.is_empty());
    let claims = optional_claims(&state, &headers);
    let conn = state.db.lock().await;
    if let Some(id) = claims.as_ref().and_then(TokenClaims::account_id) {
        if let Some(lock) = login_lock {
            if let Some(mut presence) = load_presence(&conn, id)? {
                presence
                    .as_object_mut()
                    .expect("presence object")
                    .insert("loginLock".into(), json!(lock));
                save_presence(&conn, &presence)?;
            } else {
                let account = load_account_sync(&conn, id).ok().flatten();
                let presence = json!({
                    "accountId": id,
                    "roomInstance": Value::Null,
                    "statusVisibility": 0,
                    "deviceClass": 0,
                    "vrMovementMode": 1,
                    "platform": account.as_ref().and_then(|a| a.platform).unwrap_or(0),
                    "appVersion": caller_version(claims.as_ref()).unwrap_or_else(|| GAME_VERSION.to_string()),
                    "loginLock": lock,
                    "expiresAt": now_secs() + PRESENCE_TTL_SECONDS,
                });
                save_presence(&conn, &presence)?;
            }
        }
    }
    Ok(StatusCode::OK.into_response())
}

async fn exclusive_login() -> ApiResult {
    ok(json!({ "errorCode": 0 }))
}

async fn verify_lock() -> ApiResult {
    Ok(StatusCode::OK.into_response())
}

async fn notify_disconnect(
    State(state): State<AppState>,
    headers: HeaderMap,
    body: Bytes,
) -> ApiResult {
    let fields = parse_body(&headers, &body)?;
    let player_id = field_int(&fields, "PlayerId").or_else(|| field_int(&fields, "playerId"));
    let instance_id =
        field_int(&fields, "RoomInstanceId").or_else(|| field_int(&fields, "roomInstanceId"));
    if let (Some(player_id), Some(instance_id)) = (player_id, instance_id) {
        let conn = state.db.lock().await;
        if let Some(presence) = load_presence(&conn, player_id)? {
            if room_instance_id_of(&presence) == Some(instance_id) {
                delete_presence(&conn, player_id)?;
                let _ = refresh_instance_fullness(&conn, instance_id);
            }
        }
    }
    Ok(StatusCode::OK.into_response())
}

async fn player_logout(State(state): State<AppState>, headers: HeaderMap) -> ApiResult {
    let claims = optional_claims(&state, &headers);
    let Some(id) = claims.as_ref().and_then(TokenClaims::account_id) else {
        return Ok(StatusCode::OK.into_response());
    };
    let conn = state.db.lock().await;
    if let Some(presence) = load_presence(&conn, id)? {
        let instance_id = room_instance_id_of(&presence);
        // The account-creation bootstrap seeds Orientation with instance -2. A spurious
        // logout right after signup must not wipe that seed.
        if instance_id != Some(-2) {
            delete_presence(&conn, id)?;
            if let Some(instance_id) = instance_id {
                if instance_id > 0 {
                    let _ = refresh_instance_fullness(&conn, instance_id);
                }
            }
        }
    }
    Ok(StatusCode::OK.into_response())
}

async fn batch_players_get(
    State(state): State<AppState>,
    headers: HeaderMap,
    uri: Uri,
) -> ApiResult {
    batch_players_inner(&state, &headers, uri.query(), &[], false).await
}

async fn batch_players_post(
    State(state): State<AppState>,
    headers: HeaderMap,
    uri: Uri,
    body: Bytes,
) -> ApiResult {
    let fields = parse_body(&headers, &body)?;
    batch_players_inner(&state, &headers, uri.query(), &fields, true).await
}

async fn batch_players_inner(
    state: &AppState,
    headers: &HeaderMap,
    query: Option<&str>,
    fields: &[(String, String)],
    is_post: bool,
) -> ApiResult {
    let mut raw: Vec<String> = query_pairs(query)
        .into_iter()
        .filter(|(k, _)| k.eq_ignore_ascii_case("id"))
        .map(|(_, v)| v)
        .collect();
    if is_post {
        for key in ["id", "Id", "ID"] {
            for value in form_all(fields, key) {
                let trimmed = value.trim();
                if trimmed.starts_with('[') {
                    if let Ok(values) = serde_json::from_str::<Vec<Value>>(trimmed) {
                        raw.extend(values.into_iter().filter_map(|v| match v {
                            Value::Number(n) => Some(n.to_string()),
                            Value::String(s) => Some(s),
                            _ => None,
                        }));
                        continue;
                    }
                }
                raw.push(trimmed.to_string());
            }
        }
    }
    let mut ids: Vec<i64> = Vec::new();
    for value in raw {
        if let Ok(id) = value.trim().parse::<i64>() {
            if !ids.contains(&id) {
                ids.push(id);
            }
        }
    }
    let claims = optional_claims(state, headers);
    let version = caller_version(claims.as_ref());
    if ids.is_empty() {
        return ok(json!([default_player_payload()]));
    }
    let conn = state.db.lock().await;
    let mut out = Vec::with_capacity(ids.len());
    for id in ids {
        let presence = load_presence(&conn, id)?;
        out.push(player_payload(
            id,
            presence.as_ref(),
            version.as_deref(),
            true,
        ));
    }
    ok(out)
}

async fn heartbeat(State(state): State<AppState>, headers: HeaderMap, body: Bytes) -> ApiResult {
    let claims = require_claims(&state, &headers).map_err(|_| unauthorized())?;
    let id = claims.account_id().ok_or_else(unauthorized)?;
    let fields = parse_body(&headers, &body)?;
    let posted_lock = field(&fields, "LoginLock").filter(|s| !s.is_empty());
    let version = caller_version(Some(&claims));
    let conn = state.db.lock().await;
    let mut presence = match load_presence(&conn, id)? {
        Some(p) => p,
        None => {
            return ok(player_payload(id, None, version.as_deref(), false));
        }
    };
    if let (Some(posted), Some(stored)) = (
        posted_lock.as_deref(),
        presence.get("loginLock").and_then(Value::as_str),
    ) {
        if stored != posted {
            // Superseded session: empty 200, as upstream.
            return Ok(StatusCode::OK.into_response());
        }
    }
    let mut changed = false;
    if let Some(v) = version.as_deref() {
        let current = presence
            .get("appVersion")
            .and_then(Value::as_str)
            .unwrap_or("");
        if current != v {
            presence
                .as_object_mut()
                .expect("presence object")
                .insert("appVersion".into(), json!(v));
            changed = true;
        }
    }
    let expires = presence
        .get("expiresAt")
        .and_then(Value::as_i64)
        .unwrap_or(0);
    if changed || expires - now_secs() <= PRESENCE_REFRESH_THRESHOLD {
        let instance_id = room_instance_id_of(&presence).unwrap_or(0);
        let payload = if instance_id > 0 {
            // Keep fullness current in the echoed instance.
            load_instance(&conn, instance_id)?.map(|stored| v1_instance_dto(&stored))
        } else {
            None
        };
        if let Some(instance) = payload {
            presence
                .as_object_mut()
                .expect("presence object")
                .insert("roomInstance".into(), instance);
        }
        presence
            .as_object_mut()
            .expect("presence object")
            .insert("expiresAt".into(), json!(now_secs() + PRESENCE_TTL_SECONDS));
        save_presence(&conn, &presence)?;
    }
    ok(player_payload(
        id,
        Some(&presence),
        version.as_deref(),
        false,
    ))
}

async fn set_status_visibility(
    State(state): State<AppState>,
    headers: HeaderMap,
    body: Bytes,
) -> ApiResult {
    let fields = parse_body(&headers, &body)?;
    if let Some(id) = optional_claims(&state, &headers).and_then(|c| c.account_id()) {
        if let Some(value) = field_int(&fields, "statusVisibility") {
            if (0..=3).contains(&value) {
                let conn = state.db.lock().await;
                if let Some(mut presence) = load_presence(&conn, id)? {
                    presence
                        .as_object_mut()
                        .expect("presence object")
                        .insert("statusVisibility".into(), json!(value));
                    save_presence(&conn, &presence)?;
                }
            }
        }
    }
    Ok(StatusCode::OK.into_response())
}

async fn set_vr_movement_mode(
    State(state): State<AppState>,
    headers: HeaderMap,
    body: Bytes,
) -> ApiResult {
    let fields = parse_body(&headers, &body)?;
    if let Some(id) = optional_claims(&state, &headers).and_then(|c| c.account_id()) {
        if let Some(value) = field_int(&fields, "vrMovementMode") {
            if value >= 0 {
                let conn = state.db.lock().await;
                if let Some(mut presence) = load_presence(&conn, id)? {
                    presence
                        .as_object_mut()
                        .expect("presence object")
                        .insert("vrMovementMode".into(), json!(value));
                    save_presence(&conn, &presence)?;
                }
            }
        }
    }
    Ok(StatusCode::OK.into_response())
}

async fn now_playing_put(
    State(state): State<AppState>,
    headers: HeaderMap,
    body: Bytes,
) -> ApiResult {
    let claims = require_claims(&state, &headers).map_err(|_| unauthorized())?;
    let id = claims.account_id().ok_or_else(unauthorized)?;
    let fields = parse_body(&headers, &body)?;
    let raw_title = field(&fields, "title").unwrap_or_default();
    let title: String = raw_title
        .chars()
        .filter(|c| *c != '<' && *c != '>' && !c.is_control())
        .take(100)
        .collect();
    let title = title.trim().to_string();
    let duration = field_int(&fields, "duration").unwrap_or(0);
    let position = field_int(&fields, "position").unwrap_or(-1);
    if title.is_empty() || !(1..=21_600).contains(&duration) || position < 0 {
        return Err(ApiError::bad_request("invalid now playing payload"));
    }
    let conn = state.db.lock().await;
    if let Some(mut presence) = load_presence(&conn, id)? {
        presence.as_object_mut().expect("presence object").insert(
            "nowPlaying".into(),
            json!({
                "title": title,
                "duration": duration,
                "position": position.min(duration),
                "expiresAt": now_secs() + duration,
            }),
        );
        save_presence(&conn, &presence)?;
    }
    Ok(StatusCode::OK.into_response())
}

async fn now_playing_delete(State(state): State<AppState>, headers: HeaderMap) -> ApiResult {
    let claims = require_claims(&state, &headers).map_err(|_| unauthorized())?;
    let id = claims.account_id().ok_or_else(unauthorized)?;
    let conn = state.db.lock().await;
    if let Some(mut presence) = load_presence(&conn, id)? {
        presence
            .as_object_mut()
            .expect("presence object")
            .remove("nowPlaying");
        save_presence(&conn, &presence)?;
    }
    Ok(StatusCode::OK.into_response())
}

// ---------------------------------------------------------------------------
// Avoid juniors
// ---------------------------------------------------------------------------

fn normalize_setting_key(key: &str) -> String {
    key.chars()
        .filter(|c| c.is_ascii_alphanumeric())
        .flat_map(char::to_lowercase)
        .collect()
}

fn read_avoid_juniors(conn: &Connection, account_id: i64) -> rusqlite::Result<bool> {
    let mut stmt = conn.prepare("SELECT key, value FROM player_settings WHERE account_id = ?1")?;
    let rows = stmt.query_map(params![account_id], |row| {
        Ok((row.get::<_, String>(0)?, row.get::<_, String>(1)?))
    })?;
    let wanted = normalize_setting_key("avoidJuniors");
    for row in rows {
        let (key, value) = row?;
        if normalize_setting_key(&key) == wanted {
            let parsed = serde_json::from_str::<Value>(&value).unwrap_or(Value::String(value));
            return Ok(match parsed {
                Value::Bool(b) => b,
                Value::String(s) => parse_bool(&s).unwrap_or(false),
                Value::Number(n) => n.as_i64().unwrap_or(0) != 0,
                _ => false,
            });
        }
    }
    Ok(false)
}

fn existing_setting_key(
    conn: &Connection,
    account_id: i64,
    wanted: &str,
) -> rusqlite::Result<Option<String>> {
    let mut stmt = conn.prepare("SELECT key FROM player_settings WHERE account_id = ?1")?;
    let rows = stmt.query_map(params![account_id], |row| row.get::<_, String>(0))?;
    let wanted_norm = normalize_setting_key(wanted);
    for row in rows {
        let key = row?;
        if normalize_setting_key(&key) == wanted_norm {
            return Ok(Some(key));
        }
    }
    Ok(None)
}

fn write_avoid_juniors(conn: &Connection, account_id: i64, value: bool) -> rusqlite::Result<()> {
    let key = existing_setting_key(conn, account_id, "avoidJuniors")?
        .unwrap_or_else(|| "avoidJuniors".to_string());
    conn.execute(
        "INSERT INTO player_settings (account_id, key, value) VALUES (?1, ?2, ?3)
         ON CONFLICT(account_id, key) DO UPDATE SET value = excluded.value",
        params![account_id, key, if value { "True" } else { "False" }],
    )?;
    Ok(())
}

async fn avoid_juniors_get(State(state): State<AppState>, headers: HeaderMap) -> ApiResult {
    let claims = require_claims(&state, &headers).map_err(|_| unauthorized())?;
    let id = claims.account_id().ok_or_else(unauthorized)?;
    let conn = state.db.lock().await;
    ok(Value::Bool(read_avoid_juniors(&conn, id)?))
}

async fn avoid_juniors_put(
    State(state): State<AppState>,
    headers: HeaderMap,
    body: Bytes,
) -> ApiResult {
    let claims = require_claims(&state, &headers).map_err(|_| unauthorized())?;
    let id = claims.account_id().ok_or_else(unauthorized)?;
    let fields = parse_body(&headers, &body)?;
    let posted = field(&fields, "avoidJuniors").and_then(|v| parse_bool(&v));
    let conn = state.db.lock().await;
    if let Some(value) = posted {
        write_avoid_juniors(&conn, id, value)?;
        ok(Value::Bool(value))
    } else {
        ok(Value::Bool(read_avoid_juniors(&conn, id)?))
    }
}

// ---------------------------------------------------------------------------
// Matchmaking
// ---------------------------------------------------------------------------

async fn make_matchmake(
    state: &AppState,
    headers: &HeaderMap,
    path: &str,
    fields: &[(String, String)],
    room_key: Option<&str>,
    sub_key: Option<&str>,
    mode: &str,
) -> ApiResult {
    let claims = require_claims(state, headers).map_err(|_| unauthorized())?;
    let account_id = claims.account_id().ok_or_else(unauthorized)?;
    let correlation_id = read_correlation_id(fields);
    let join_mode = field_int(fields, "JoinMode").unwrap_or(0);
    let want_private = join_mode == 2;
    let login_lock = field(fields, "LoginLock").filter(|s| !s.is_empty());
    let version = caller_version(Some(&claims));
    let build = caller_build(Some(&claims));

    let conn = state.db.lock().await;
    let account = load_account_sync(&conn, account_id).ok().flatten();
    let username = account
        .as_ref()
        .map(|a| a.username.clone())
        .unwrap_or_else(|| format!("Player{account_id}"));
    let prev = load_presence(&conn, account_id)?;
    let prev_instance_id = prev.as_ref().and_then(room_instance_id_of);
    let prev_instance = prev
        .as_ref()
        .and_then(|p| p.get("roomInstance"))
        .and_then(Value::as_object)
        .cloned();

    let instance_dto: Value = match mode {
        "dorm" => {
            let info = ensure_player_dorm(&conn, account_id)?;
            let mut existing: Option<Value> = None;
            {
                let mut stmt = conn.prepare(
                    "SELECT data FROM room_instances WHERE room_id = ?1 ORDER BY room_instance_id ASC",
                )?;
                let rows = stmt.query_map(params![info.room_id], |row| row.get::<_, String>(0))?;
                for row in rows {
                    let Ok(stored) = serde_json::from_str::<Value>(&row?) else {
                        continue;
                    };
                    let stored_build = stored
                        .get("gameVersion")
                        .and_then(Value::as_str)
                        .unwrap_or("");
                    if build_of_version(stored_build) == build {
                        existing = Some(stored);
                        break;
                    }
                }
            }
            let stored = match existing {
                Some(existing) => existing,
                None => {
                    create_instance(&conn, &info, account_id, &username, true, &build, 0, 0, 2)?
                }
            };
            v1_instance_dto(&stored)
        }
        "none" => {
            let existing_instance = prev_instance.as_ref().and_then(|ri| {
                let id = ri
                    .get("roomInstanceId")
                    .and_then(Value::as_i64)
                    .unwrap_or(0);
                load_instance(&conn, id)
                    .ok()
                    .flatten()
                    .map(|stored| v1_instance_dto(&stored))
            });
            match prev_instance.as_ref().and_then(|ri| {
                let id = ri
                    .get("roomInstanceId")
                    .and_then(Value::as_i64)
                    .unwrap_or(0);
                if id == -2 {
                    // Orientation seed: return it as-is, preserving the bootstrap row.
                    Some(Value::Object(ri.clone()))
                } else {
                    existing_instance
                }
            }) {
                Some(instance) => instance,
                None => {
                    let info = ensure_player_dorm(&conn, account_id)?;
                    let stored = create_or_reuse_dorm(
                        &conn,
                        &info,
                        account_id,
                        &username,
                        &build,
                        prev_instance_id,
                    )?;
                    v1_instance_dto(&stored)
                }
            }
        }
        "instance" => {
            let instance_key = room_key.unwrap_or("");
            let id: i64 = instance_key
                .parse()
                .map_err(|_| ApiError::bad_request("invalid instance id"))?;
            let Some(stored) = load_instance(&conn, id)? else {
                return ok(matchmake_response(path, 20, None, &correlation_id));
            };
            let stored_build = stored
                .get("gameVersion")
                .and_then(Value::as_str)
                .unwrap_or("");
            if build_of_version(stored_build) != build {
                return ok(matchmake_response(path, 20, None, &correlation_id));
            }
            v1_instance_dto(&stored)
        }
        "player" => {
            let target_id: i64 = room_key
                .and_then(|s| s.parse().ok())
                .ok_or_else(|| ApiError::bad_request("invalid player id"))?;
            let Some(target_presence) = load_presence(&conn, target_id)? else {
                return ok(matchmake_response(path, 20, None, &correlation_id));
            };
            let Some(target_instance_id) = room_instance_id_of(&target_presence) else {
                return ok(matchmake_response(path, 20, None, &correlation_id));
            };
            let Some(stored) = load_instance(&conn, target_instance_id)? else {
                return ok(matchmake_response(path, 20, None, &correlation_id));
            };
            let stored_build = stored
                .get("gameVersion")
                .and_then(Value::as_str)
                .unwrap_or("");
            if build_of_version(stored_build) != build {
                return ok(matchmake_response(path, 20, None, &correlation_id));
            }
            v1_instance_dto(&stored)
        }
        "club" | "event" => {
            // Resolve the target room from the club/event table when present.
            let target_id: i64 = room_key.and_then(|s| s.parse().ok()).unwrap_or(0);
            let room_id: Option<i64> = if mode == "club" {
                let data: Option<String> = conn
                    .query_row(
                        "SELECT data FROM clubs WHERE club_id = ?1",
                        params![target_id],
                        |row| row.get(0),
                    )
                    .optional()?;
                data.and_then(|d| serde_json::from_str::<Value>(&d).ok())
                    .and_then(|v| {
                        value_i64(
                            &v,
                            &["clubhouseRoomId", "ClubhouseRoomId", "roomId", "RoomId"],
                        )
                    })
            } else {
                let data: Option<String> = conn
                    .query_row(
                        "SELECT data FROM player_events WHERE event_id = ?1",
                        params![target_id],
                        |row| row.get(0),
                    )
                    .optional()?;
                data.and_then(|d| serde_json::from_str::<Value>(&d).ok())
                    .and_then(|v| value_i64(&v, &["roomId", "RoomId"]))
            };
            let Some(room_id) = room_id else {
                return ok(matchmake_response(path, 20, None, &correlation_id));
            };
            let Some(room) = find_room(&conn, &room_id.to_string())? else {
                return ok(matchmake_response(path, 20, None, &correlation_id));
            };
            let info = room_info(&room, None, None);
            let existing =
                existing_joinable_instance(&conn, &info, &build, false, prev_instance_id)?;
            let stored = match existing {
                Some(existing) => existing,
                None => create_instance(
                    &conn,
                    &info,
                    account_id,
                    &username,
                    false,
                    &build,
                    if mode == "event" { target_id } else { 0 },
                    if mode == "club" { target_id } else { 0 },
                    if mode == "event" { 6 } else { 0 },
                )?,
            };
            v1_instance_dto(&stored)
        }
        _ => {
            // Room matchmake (by id or name, with an optional subroom).
            let key = room_key.unwrap_or("");
            let Some(room) = find_room(&conn, key)? else {
                return ok(matchmake_response(path, 20, None, &correlation_id));
            };
            if room_is_dorm(&room) {
                let info = ensure_player_dorm(&conn, account_id)?;
                let stored = create_or_reuse_dorm(
                    &conn,
                    &info,
                    account_id,
                    &username,
                    &build,
                    prev_instance_id,
                )?;
                v1_instance_dto(&stored)
            } else {
                let info = room_info(&room, None, sub_key.and_then(|s| s.parse::<i64>().ok()));
                if !info.is_published {
                    let staff = claims.is_staff();
                    if !staff && info.creator_id != account_id {
                        return ok(matchmake_response(path, 25, None, &correlation_id));
                    }
                }
                let exclude = prev_instance_id.filter(|_id| {
                    prev_instance
                        .as_ref()
                        .and_then(|ri| ri.get("roomId"))
                        .and_then(Value::as_i64)
                        == Some(info.room_id)
                });
                let stored = if want_private {
                    create_instance(&conn, &info, account_id, &username, true, &build, 0, 0, 0)?
                } else {
                    match existing_joinable_instance(&conn, &info, &build, false, exclude)? {
                        Some(existing) => {
                            if let Some(stored) = existing.as_object() {
                                // Keep the hidden fields that the stored row already has.
                                Value::Object(stored.clone())
                            } else {
                                existing
                            }
                        }
                        None => create_instance(
                            &conn, &info, account_id, &username, false, &build, 0, 0, 0,
                        )?,
                    }
                };
                v1_instance_dto(&stored)
            }
        }
    };

    let mut presence_override_ok = false;
    if let Some(ri) = prev_instance.as_ref() {
        if ri.get("roomInstanceId").and_then(Value::as_i64) == Some(-2)
            && mode == "none"
            && instance_dto.get("roomInstanceId").and_then(Value::as_i64) == Some(-2)
        {
            presence_override_ok = true;
        }
    }
    if presence_override_ok {
        let mut presence = prev.clone().unwrap_or_else(|| json!({}));
        let obj = presence.as_object_mut().expect("presence object");
        obj.insert("expiresAt".into(), json!(now_secs() + PRESENCE_TTL_SECONDS));
        save_presence(&conn, &presence)?;
    } else {
        enter_room(
            &conn,
            state,
            account_id,
            &instance_dto,
            version.as_deref(),
            &build,
        )?;
        if let Some(lock) = login_lock {
            if let Some(presence) = load_presence(&conn, account_id)? {
                let mut presence = presence;
                presence
                    .as_object_mut()
                    .expect("presence object")
                    .insert("loginLock".into(), json!(lock));
                save_presence(&conn, &presence)?;
            }
        }
    }

    // Party invite fan-out: notify each AdditionalPlayerIds member. The notification
    // payload is stored for the notify service to deliver later.
    let additional = field(fields, "AdditionalPlayerIds")
        .or_else(|| field(fields, "additionalPlayerIds"))
        .unwrap_or_default();
    let mut invited: Vec<i64> = Vec::new();
    for part in additional.split(',') {
        let trimmed = part
            .trim()
            .trim_matches(|c| c == '[' || c == ']' || c == '"');
        if let Ok(pid) = trimmed.parse::<i64>() {
            if pid > 0 && pid != account_id && !invited.contains(&pid) {
                invited.push(pid);
            }
        }
    }
    let room_id = instance_dto
        .get("roomId")
        .and_then(Value::as_i64)
        .unwrap_or(0);
    for player_id in invited {
        let payload = json!({
            "notificationType": "MessageReceived",
            "messageType": "GameInvite",
            "fromPlayerId": account_id,
            "roomInstance": instance_dto,
            "roomId": room_id,
        });
        let _ = conn.execute(
            "INSERT INTO notifications (account_id, data, read, created_at) VALUES (?1, ?2, 0, ?3)",
            params![player_id, payload.to_string(), now_secs()],
        );
    }

    ok(matchmake_response(
        path,
        0,
        Some(&instance_dto),
        &correlation_id,
    ))
}

fn create_or_reuse_dorm(
    conn: &Connection,
    info: &RoomInfo,
    account_id: i64,
    username: &str,
    build: &str,
    exclude_id: Option<i64>,
) -> rusqlite::Result<Value> {
    let mut stmt = conn.prepare(
        "SELECT data FROM room_instances WHERE room_id = ?1 ORDER BY room_instance_id ASC",
    )?;
    let rows = stmt.query_map(params![info.room_id], |row| row.get::<_, String>(0))?;
    for row in rows {
        let Ok(stored) = serde_json::from_str::<Value>(&row?) else {
            continue;
        };
        let id = stored
            .get("roomInstanceId")
            .and_then(Value::as_i64)
            .unwrap_or(0);
        if exclude_id == Some(id) {
            continue;
        }
        let stored_build = stored
            .get("gameVersion")
            .and_then(Value::as_str)
            .unwrap_or("");
        if build_of_version(stored_build) != build {
            continue;
        }
        return Ok(stored);
    }
    create_instance(conn, info, account_id, username, true, build, 0, 0, 2)
}

async fn matchmake_dorm_or_none(
    State(state): State<AppState>,
    headers: HeaderMap,
    uri: Uri,
    body: Bytes,
    path: &str,
) -> ApiResult {
    let fields = parse_body(&headers, &body)?;
    let _ = uri;
    make_matchmake(
        &state,
        &headers,
        path,
        &fields,
        None,
        None,
        if path.ends_with("/none") {
            "none"
        } else {
            "dorm"
        },
    )
    .await
}

async fn matchmake_dorm(
    State(state): State<AppState>,
    headers: HeaderMap,
    uri: Uri,
    body: Bytes,
) -> ApiResult {
    matchmake_dorm_or_none(State(state), headers, uri, body, "/matchmake/dorm").await
}

async fn matchmake_none(
    State(state): State<AppState>,
    headers: HeaderMap,
    uri: Uri,
    body: Bytes,
) -> ApiResult {
    matchmake_dorm_or_none(State(state), headers, uri, body, "/matchmake/none").await
}

async fn matchmake_room(
    State(state): State<AppState>,
    Path(room_key): Path<String>,
    headers: HeaderMap,
    body: Bytes,
) -> ApiResult {
    let fields = parse_body(&headers, &body)?;
    make_matchmake(
        &state,
        &headers,
        "/matchmake/room",
        &fields,
        Some(&room_key),
        None,
        "room",
    )
    .await
}

async fn matchmake_room_sub(
    State(state): State<AppState>,
    Path((room_key, sub_key)): Path<(String, String)>,
    headers: HeaderMap,
    body: Bytes,
) -> ApiResult {
    let fields = parse_body(&headers, &body)?;
    make_matchmake(
        &state,
        &headers,
        "/matchmake/room",
        &fields,
        Some(&room_key),
        Some(&sub_key),
        "room",
    )
    .await
}

async fn matchmake_v2_room(
    State(state): State<AppState>,
    Path(room_key): Path<String>,
    headers: HeaderMap,
    body: Bytes,
) -> ApiResult {
    let fields = parse_body(&headers, &body)?;
    make_matchmake(
        &state,
        &headers,
        "/matchmake/v2/room",
        &fields,
        Some(&room_key),
        None,
        "room",
    )
    .await
}

async fn matchmake_v2_room_sub(
    State(state): State<AppState>,
    Path((room_key, sub_key)): Path<(String, String)>,
    headers: HeaderMap,
    body: Bytes,
) -> ApiResult {
    let fields = parse_body(&headers, &body)?;
    make_matchmake(
        &state,
        &headers,
        "/matchmake/v2/room",
        &fields,
        Some(&room_key),
        Some(&sub_key),
        "room",
    )
    .await
}

async fn matchmake_player(
    State(state): State<AppState>,
    Path(player_id): Path<String>,
    uri: Uri,
    headers: HeaderMap,
    body: Bytes,
) -> ApiResult {
    let fields = parse_body(&headers, &body)?;
    let path = if uri.path().starts_with("/matchmake/v2/") {
        "/matchmake/v2/player"
    } else {
        "/matchmake/player"
    };
    make_matchmake(
        &state,
        &headers,
        path,
        &fields,
        Some(&player_id),
        None,
        "player",
    )
    .await
}

async fn matchmake_instance(
    State(state): State<AppState>,
    Path(instance_id): Path<String>,
    headers: HeaderMap,
    body: Bytes,
) -> ApiResult {
    let fields = parse_body(&headers, &body)?;
    make_matchmake(
        &state,
        &headers,
        "/matchmake/instance",
        &fields,
        Some(&instance_id),
        None,
        "instance",
    )
    .await
}

async fn matchmake_club(
    State(state): State<AppState>,
    Path(club_id): Path<String>,
    headers: HeaderMap,
    body: Bytes,
) -> ApiResult {
    let fields = parse_body(&headers, &body)?;
    make_matchmake(
        &state,
        &headers,
        "/matchmake/club",
        &fields,
        Some(&club_id),
        None,
        "club",
    )
    .await
}

async fn matchmake_event(
    State(state): State<AppState>,
    Path(event_id): Path<String>,
    headers: HeaderMap,
    body: Bytes,
) -> ApiResult {
    let fields = parse_body(&headers, &body)?;
    make_matchmake(
        &state,
        &headers,
        "/matchmake/event",
        &fields,
        Some(&event_id),
        None,
        "event",
    )
    .await
}

async fn matchmake_invite(
    State(state): State<AppState>,
    Path(_invite_id): Path<String>,
    headers: HeaderMap,
    body: Bytes,
) -> ApiResult {
    let claims = require_claims(&state, &headers).map_err(|_| unauthorized())?;
    let _ = claims.account_id().ok_or_else(unauthorized)?;
    let fields = parse_body(&headers, &body)?;
    let correlation_id = read_correlation_id(&fields);
    ok(matchmake_response(
        "/matchmake/invite/",
        20,
        None,
        &correlation_id,
    ))
}

// ---------------------------------------------------------------------------
// Connection info, QoS, Tachyon
// ---------------------------------------------------------------------------

async fn connection_info(State(state): State<AppState>, headers: HeaderMap, uri: Uri) -> ApiResult {
    let claims = require_claims(&state, &headers).map_err(|_| unauthorized())?;
    let id = claims.account_id().ok_or_else(unauthorized)?;
    let account = load_account(&state, id).await?;
    let conn = state.db.lock().await;
    let presence = load_presence(&conn, id)?;
    let mut instance_id = presence.as_ref().and_then(room_instance_id_of).unwrap_or(0);
    let mut photon_room_id = presence
        .as_ref()
        .and_then(|p| p.get("roomInstance"))
        .and_then(|ri| ri.get("photonRoomId"))
        .and_then(Value::as_str)
        .unwrap_or("")
        .to_string();
    if photon_room_id.is_empty() {
        if let Some(requested) =
            query_get(uri.query(), "roomInstanceId").and_then(|v| v.parse::<i64>().ok())
        {
            if let Some(stored) = load_instance(&conn, requested)? {
                instance_id = stored
                    .get("roomInstanceId")
                    .and_then(Value::as_i64)
                    .unwrap_or(0);
                photon_room_id = stored
                    .get("photonRoomId")
                    .and_then(Value::as_str)
                    .unwrap_or("")
                    .to_string();
            }
        }
    }
    let region = photon_region();
    let realtime_app = var_or(&state.config.photon_realtime_app_id, "");
    let voice_app = var_or(&state.config.photon_voice_app_id, "");
    let chat_app = var_or(&state.config.photon_chat_app_id, "");
    let platform = presence
        .as_ref()
        .and_then(|p| p.get("platform"))
        .and_then(Value::as_i64)
        .or_else(|| account.as_ref().and_then(|a| a.platform))
        .unwrap_or(0);
    let device_class = presence
        .as_ref()
        .and_then(|p| p.get("deviceClass"))
        .and_then(Value::as_i64)
        .unwrap_or(0);
    let platform_id = account
        .as_ref()
        .and_then(|a| a.platform_id.clone())
        .unwrap_or_default();
    let now = now_secs();
    let photon_claims = json!({
        "sub": id.to_string(),
        "rn.platid": platform_id,
        "rn.plat": platform.to_string(),
        "rn.deviceclass": device_class.to_string(),
        "rn.env": "prod",
        "exp": now + crate::auth::TOKEN_TTL_SECONDS,
        "aud": realtime_app,
    });
    let photon_auth_token = sign_jwt(&photon_claims, &state.config.jwt_secret);

    let event_id = if instance_id > 0 {
        load_instance(&conn, instance_id)?
            .and_then(|stored| stored.get("eventId").and_then(Value::as_i64))
            .unwrap_or(0)
    } else {
        0
    };
    let pool = tachyon_pool(&state.config.tachyon_host_port, "tachyon-");
    let (voice_connection_info, voice_server_id) = tachyon_server_for(&pool, instance_id, event_id);

    drop(conn);
    ok(json!({
        "success": true,
        "value": {
            "photonAuthToken": photon_auth_token,
            "photonRealtimeAppId": realtime_app,
            "photonVoiceAppId": voice_app,
            "photonChatAppId": chat_app,
            "photonRegion": region,
            "photonRoomId": photon_room_id,
            "voiceConnectionInfo": voice_connection_info,
            "voiceServerId": voice_server_id,
            "experiments": {
                "networkTransformSyncInterval": 10.0,
                "shouldUseUnreliableOnChange": false,
                "shouldAvoidDiscontinuityRPCs": true,
                "shouldAvoidRedundantDiscontinuity": false,
                "r2RuntimeStaticBaking": true,
                "r2AutoEmbodiment": true,
                "r2RuntimeStaticBakingMinShapeThreshold": 1,
                "r2UseCheapReplicas": true,
                "shouldUseGameServerNetworking": false,
            },
        },
        "error": null,
    }))
}

async fn qos_regions() -> ApiResult {
    let regions: Vec<Value> = QOS_REGIONS
        .iter()
        .map(|(id, address)| json!({"id": id, "address": address}))
        .collect();
    ok(regions)
}

async fn ack_ok() -> ApiResult {
    Ok(StatusCode::OK.into_response())
}

async fn tachyon_instance(State(state): State<AppState>, uri: Uri) -> ApiResult {
    let Some(player_id) = query_get(uri.query(), "id").and_then(|v| v.trim().parse::<i64>().ok())
    else {
        return ok(0);
    };
    let conn = state.db.lock().await;
    let instance_id = load_presence(&conn, player_id)?
        .and_then(|p| room_instance_id_of(&p))
        .unwrap_or(0);
    ok(instance_id)
}

async fn tachyon_event(State(state): State<AppState>, uri: Uri) -> ApiResult {
    let instance_id = query_get(uri.query(), "instance").and_then(|v| v.parse::<i64>().ok());
    let account_id = query_get(uri.query(), "account").and_then(|v| v.parse::<i64>().ok());
    let Some(instance_id) = instance_id else {
        return ok(json!({"eventId": 0, "canBroadcast": false}));
    };
    let conn = state.db.lock().await;
    let Some(stored) = load_instance(&conn, instance_id)? else {
        return ok(json!({"eventId": 0, "canBroadcast": false}));
    };
    let event_id = stored.get("eventId").and_then(Value::as_i64).unwrap_or(0);
    if event_id <= 0 {
        return ok(json!({"eventId": 0, "canBroadcast": false}));
    }
    let can_broadcast = if let Some(account_id) = account_id {
        let data: Option<String> = conn
            .query_row(
                "SELECT data FROM player_events WHERE event_id = ?1",
                params![event_id],
                |row| row.get(0),
            )
            .optional()?;
        data.and_then(|d| serde_json::from_str::<Value>(&d).ok())
            .and_then(|event| {
                let creator = value_i64(&event, &["creatorAccountId", "CreatorAccountId"]);
                let multi =
                    value_bool(&event, &["isMultiInstance", "IsMultiInstance"]).unwrap_or(true);
                (creator == Some(account_id) && multi).then_some(true)
            })
            .unwrap_or(false)
    } else {
        false
    };
    ok(json!({"eventId": event_id, "canBroadcast": can_broadcast}))
}

async fn tachyon_broadcast(
    State(state): State<AppState>,
    headers: HeaderMap,
    body: Bytes,
) -> ApiResult {
    let claims = require_claims(&state, &headers).map_err(|_| unauthorized())?;
    let account_id = claims.account_id().ok_or_else(unauthorized)?;
    let fields = parse_body(&headers, &body)?;
    let Some(instance_id) = field_int(&fields, "instance") else {
        return Err(ApiError::bad_request("instance is required"));
    };
    let Some(active) = field_bool(&fields, "active") else {
        return Err(ApiError::bad_request("active is required"));
    };
    let conn = state.db.lock().await;
    let event_id = load_instance(&conn, instance_id)?
        .and_then(|stored| stored.get("eventId").and_then(Value::as_i64))
        .unwrap_or(0);
    if event_id <= 0 {
        return ok(json!({"eventId": 0, "broadcasting": false}));
    }
    let event: Option<Value> = conn
        .query_row(
            "SELECT data FROM player_events WHERE event_id = ?1",
            params![event_id],
            |row| row.get::<_, String>(0),
        )
        .optional()?
        .and_then(|d| serde_json::from_str(&d).ok());
    let creator = event
        .as_ref()
        .and_then(|e| value_i64(e, &["creatorAccountId", "CreatorAccountId"]));
    if creator != Some(account_id) {
        return ok(json!({"eventId": event_id, "broadcasting": false}));
    }
    let _ = active;
    ok(json!({"eventId": event_id, "broadcasting": active}))
}

// ---------------------------------------------------------------------------
// Invite and room instance management
// ---------------------------------------------------------------------------

async fn invite(State(state): State<AppState>, headers: HeaderMap, body: Bytes) -> ApiResult {
    let claims = require_claims(&state, &headers).map_err(|_| unauthorized())?;
    let from_id = claims.account_id().ok_or_else(unauthorized)?;
    let fields = parse_body(&headers, &body)?;
    let player_id: i64 = field_int(&fields, "playerId")
        .or_else(|| field_int(&fields, "PlayerId"))
        .filter(|v| *v > 0)
        .ok_or_else(|| ApiError::bad_request("playerId must be a non-zero integer"))?;
    let conn = state.db.lock().await;
    let mut room_id: Option<i64> = None;
    let instance_id =
        field_int(&fields, "roomInstanceId").or_else(|| field_int(&fields, "RoomInstanceId"));
    let resolved_instance_id = if let Some(id) = instance_id {
        Some(id)
    } else {
        load_presence(&conn, from_id)?.and_then(|p| room_instance_id_of(&p))
    };
    if let Some(id) = resolved_instance_id {
        if let Some(stored) = load_instance(&conn, id)? {
            room_id = stored.get("roomId").and_then(Value::as_i64);
        }
    }
    let invite_id = (now_secs() % 1_000_000) * 1000 + (player_id % 1000);
    let payload = json!({
        "notificationType": "MessageReceived",
        "messageType": "GameInvite",
        "fromPlayerId": from_id,
        "roomInstanceId": resolved_instance_id,
        "roomId": room_id,
    });
    let _ = conn.execute(
        "INSERT INTO notifications (account_id, data, read, created_at) VALUES (?1, ?2, 0, ?3)",
        params![player_id, payload.to_string(), now_secs()],
    );
    ok(json!({
        "RoomInviteId": invite_id,
        "FromPlayerId": from_id,
        "ToPlayerId": player_id,
        "RoomId": room_id,
    }))
}

async fn room_instances_list(
    State(state): State<AppState>,
    Path(room_id): Path<String>,
    headers: HeaderMap,
) -> ApiResult {
    let claims = require_claims(&state, &headers).map_err(|_| unauthorized())?;
    let caller = claims.account_id().ok_or_else(unauthorized)?;
    let room_id: i64 = room_id
        .parse()
        .map_err(|_| ApiError::bad_request("invalid room id"))?;
    let conn = state.db.lock().await;
    let Some(room) = find_room(&conn, &room_id.to_string())? else {
        return Err(ApiError::not_found("room not found"));
    };
    if room_creator(&room) != Some(caller) && !claims.is_staff() {
        return Err(ApiError::forbidden("not allowed"));
    }
    let mut stmt = conn.prepare(
        "SELECT data FROM room_instances WHERE room_id = ?1 ORDER BY room_instance_id ASC",
    )?;
    let rows = stmt.query_map(params![room_id], |row| row.get::<_, String>(0))?;
    let now = now_secs();
    let presences: Vec<Value> = {
        let mut ps = conn.prepare("SELECT data FROM presence")?;
        let list = ps
            .query_map([], |row| row.get::<_, String>(0))?
            .filter_map(Result::ok)
            .filter_map(|d| serde_json::from_str::<Value>(&d).ok())
            .filter(|p| p.get("expiresAt").and_then(Value::as_i64).unwrap_or(0) > now)
            .collect();
        list
    };
    let mut out = Vec::new();
    for row in rows {
        let Ok(stored) = serde_json::from_str::<Value>(&row?) else {
            continue;
        };
        let id = stored
            .get("roomInstanceId")
            .and_then(Value::as_i64)
            .unwrap_or(0);
        let player_ids: Vec<i64> = presences
            .iter()
            .filter(|p| room_instance_id_of(p) == Some(id))
            .filter_map(|p| p.get("accountId").and_then(Value::as_i64))
            .collect();
        out.push(json!({
            "roomInstanceId": id,
            "roomId": stored.get("roomId").and_then(Value::as_i64).unwrap_or(room_id),
            "subRoomId": stored.get("subRoomId").and_then(Value::as_i64).unwrap_or(0),
            "isFull": stored.get("isFull").and_then(Value::as_bool).unwrap_or(false),
            "createdAt": stored.get("createdAt").and_then(Value::as_str).unwrap_or(""),
            "playerIds": player_ids,
        }));
    }
    ok(out)
}

async fn room_instances_clear(
    State(state): State<AppState>,
    Path(room_id): Path<String>,
    headers: HeaderMap,
) -> ApiResult {
    let claims = require_claims(&state, &headers).map_err(|_| unauthorized())?;
    let caller = claims.account_id().ok_or_else(unauthorized)?;
    let room_id: i64 = room_id
        .parse()
        .map_err(|_| ApiError::bad_request("invalid room id"))?;
    let conn = state.db.lock().await;
    let Some(room) = find_room(&conn, &room_id.to_string())? else {
        return Err(ApiError::not_found("room not found"));
    };
    if room_creator(&room) != Some(caller) && !claims.is_staff() {
        return Err(ApiError::forbidden("not allowed"));
    }
    // Clear presence of everyone standing in this room's instances, then remove those
    // instances. This is the local equivalent of upstream's rematchmake sweep.
    let now = now_secs();
    let mut ids: HashSet<i64> = HashSet::new();
    {
        let mut stmt = conn.prepare("SELECT data FROM room_instances WHERE room_id = ?1")?;
        let rows = stmt.query_map(params![room_id], |row| row.get::<_, String>(0))?;
        for row in rows {
            if let Ok(stored) = serde_json::from_str::<Value>(&row?) {
                if let Some(id) = stored.get("roomInstanceId").and_then(Value::as_i64) {
                    ids.insert(id);
                }
            }
        }
    }
    let mut cleared = 0usize;
    {
        let mut stmt = conn.prepare("SELECT account_id, data FROM presence")?;
        let rows: Vec<(i64, String)> = stmt
            .query_map([], |row| Ok((row.get(0)?, row.get(1)?)))?
            .collect::<Result<_, _>>()?;
        for (account_id, data) in rows {
            let Ok(presence) = serde_json::from_str::<Value>(&data) else {
                continue;
            };
            if presence
                .get("expiresAt")
                .and_then(Value::as_i64)
                .unwrap_or(0)
                <= now
            {
                continue;
            }
            if room_instance_id_of(&presence)
                .map(|id| ids.contains(&id))
                .unwrap_or(false)
            {
                delete_presence(&conn, account_id)?;
                cleared += 1;
            }
        }
    }
    for id in &ids {
        conn.execute(
            "DELETE FROM room_instances WHERE room_instance_id = ?1",
            params![id],
        )?;
    }
    ok(json!({
        "deleted": ids.len() as i64,
        "clearedPresence": cleared as i64,
        "players": [],
    }))
}

async fn instance_report_join_result() -> ApiResult {
    Ok(StatusCode::OK.into_response())
}

async fn instance_set_in_progress(
    State(state): State<AppState>,
    Path(instance_id): Path<String>,
    headers: HeaderMap,
    body: Bytes,
) -> ApiResult {
    let claims = require_claims(&state, &headers).map_err(|_| unauthorized())?;
    let caller = claims.account_id().ok_or_else(unauthorized)?;
    let instance_id: i64 = instance_id
        .parse()
        .map_err(|_| ApiError::bad_request("invalid instance id"))?;
    let fields = parse_body(&headers, &body)?;
    let value = field_bool(&fields, "inProgress").unwrap_or(false);
    let conn = state.db.lock().await;
    let Some(mut stored) = load_instance(&conn, instance_id)? else {
        return Err(ApiError::not_found("instance not found"));
    };
    let owner = stored.get("ownerAccountId").and_then(Value::as_i64);
    if owner != Some(caller) && !claims.is_staff() {
        return Err(ApiError::forbidden("only the instance owner can do that"));
    }
    stored
        .as_object_mut()
        .expect("instance object")
        .insert("isInProgress".into(), json!(value));
    save_instance(&conn, &stored)?;
    Ok(StatusCode::OK.into_response())
}

async fn instance_set_match_policy(
    State(state): State<AppState>,
    Path(instance_id): Path<String>,
    headers: HeaderMap,
    body: Bytes,
) -> ApiResult {
    let claims = require_claims(&state, &headers).map_err(|_| unauthorized())?;
    let caller = claims.account_id().ok_or_else(unauthorized)?;
    let instance_id: i64 = instance_id
        .parse()
        .map_err(|_| ApiError::bad_request("invalid instance id"))?;
    let fields = parse_body(&headers, &body)?;
    let policy = field_int(&fields, "policy").unwrap_or(-1);
    if !(0..=2).contains(&policy) {
        return Err(ApiError::bad_request("policy must be 0, 1, or 2"));
    }
    let conn = state.db.lock().await;
    let Some(mut stored) = load_instance(&conn, instance_id)? else {
        return Err(ApiError::not_found("instance not found"));
    };
    let owner = stored.get("ownerAccountId").and_then(Value::as_i64);
    if owner != Some(caller) && !claims.is_staff() {
        return Err(ApiError::forbidden("only the instance owner can do that"));
    }
    stored
        .as_object_mut()
        .expect("instance object")
        .insert("matchmakingPolicy".into(), json!(policy));
    save_instance(&conn, &stored)?;
    Ok(StatusCode::OK.into_response())
}

async fn instance_mark_private(
    State(state): State<AppState>,
    Path(instance_id): Path<String>,
    headers: HeaderMap,
) -> ApiResult {
    let claims = require_claims(&state, &headers).map_err(|_| unauthorized())?;
    let caller = claims.account_id().ok_or_else(unauthorized)?;
    let instance_id: i64 = instance_id
        .parse()
        .map_err(|_| ApiError::bad_request("invalid instance id"))?;
    let conn = state.db.lock().await;
    let Some(mut stored) = load_instance(&conn, instance_id)? else {
        return Err(ApiError::not_found("instance not found"));
    };
    let owner = stored.get("ownerAccountId").and_then(Value::as_i64);
    if owner != Some(caller) && !claims.is_staff() {
        return Err(ApiError::forbidden("only the instance owner can do that"));
    }
    stored
        .as_object_mut()
        .expect("instance object")
        .insert("isPrivate".into(), json!(true));
    save_instance(&conn, &stored)?;
    ok(v1_instance_dto(&stored))
}

async fn most_active_clubhouses() -> ApiResult {
    ok(Vec::<Value>::new())
}

async fn requiring_rooms() -> ApiResult {
    ok(Vec::<Value>::new())
}

async fn openapi() -> ApiResult {
    ok(json!({
        "openapi": "3.1.0",
        "info": {"title": "recflare match (Rust)", "version": env!("CARGO_PKG_VERSION")},
        "paths": {}
    }))
}

pub fn router() -> Router<AppState> {
    Router::new()
        .route("/player/login", post(player_login))
        .route("/player/exclusivelogin", post(exclusive_login))
        .route("/player/verifylock", post(verify_lock))
        .route("/player/notifydisconnect", post(notify_disconnect))
        .route("/player/logout", post(player_logout))
        .route("/player", get(batch_players_get).post(batch_players_post))
        .route("/player/heartbeat", post(heartbeat))
        .route("/player/statusvisibility", put(set_status_visibility))
        .route("/player/vrmovementmode", put(set_vr_movement_mode))
        .route(
            "/player/nowplaying",
            put(now_playing_put).delete(now_playing_delete),
        )
        .route(
            "/player/avoidjuniors",
            get(avoid_juniors_get).put(avoid_juniors_put),
        )
        .route("/player/connection-info", get(connection_info))
        .route("/player/qos", get(qos_regions))
        .route("/player/photonregionpings", put(ack_ok))
        .route("/player/gameserverregionpings", put(ack_ok))
        .route("/tachyon", get(tachyon_instance))
        .route("/tachyon/event", get(tachyon_event))
        .route("/tachyon/broadcast", post(tachyon_broadcast))
        .route(
            "/clubhousesearch/mostactivenow",
            get(most_active_clubhouses),
        )
        .route("/matchmake/dorm", post(matchmake_dorm))
        .route("/matchmake/none", post(matchmake_none))
        .route("/matchmake/room/{room_key}", post(matchmake_room))
        .route(
            "/matchmake/room/{room_key}/{sub_key}",
            post(matchmake_room_sub),
        )
        .route("/matchmake/v2/room/{room_key}", post(matchmake_v2_room))
        .route(
            "/matchmake/v2/room/{room_key}/{sub_key}",
            post(matchmake_v2_room_sub),
        )
        .route("/matchmake/player/{player_id}", post(matchmake_player))
        .route("/matchmake/v2/player/{player_id}", post(matchmake_player))
        .route(
            "/matchmake/instance/{instance_id}",
            post(matchmake_instance),
        )
        .route("/matchmake/club/{club_id}", post(matchmake_club))
        .route("/matchmake/event/{event_id}", post(matchmake_event))
        .route("/matchmake/invite/{invite_id}", post(matchmake_invite))
        .route("/invite", post(invite))
        .route("/room/{room_id}/instances", get(room_instances_list))
        .route(
            "/room/{room_id}/instances/clear",
            post(room_instances_clear),
        )
        .route(
            "/roominstance/{instance_id}/reportjoinresult",
            post(instance_report_join_result),
        )
        .route(
            "/roominstance/{instance_id}/inprogress",
            put(instance_set_in_progress),
        )
        .route(
            "/roominstance/{instance_id}/matchpolicy",
            put(instance_set_match_policy),
        )
        .route(
            "/roominstance/{instance_id}/markprivate",
            post(instance_mark_private),
        )
        .route("/rooms/requiring/developer", get(requiring_rooms))
        .route("/rooms/requiring/rrplus", get(requiring_rooms))
        .route("/openapi.json", get(openapi))
}

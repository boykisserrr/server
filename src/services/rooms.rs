use std::collections::{HashMap, HashSet};

use axum::{
    Json, Router,
    body::Bytes,
    extract::{Path, State},
    http::{HeaderMap, StatusCode, Uri, header},
    response::IntoResponse,
    routing::{delete, get, post, put},
};
use rusqlite::{Connection, OptionalExtension, params};
use serde_json::{Map, Value, json};

use crate::{
    auth::{load_account, optional_claims, require_account},
    error::{ApiError, ApiResult},
    state::AppState,
    util::{form_all, form_first, now_iso, now_secs, parse_form_like, query_get, query_pairs},
};

const DEFAULT_SUBROOM_SCENE: &str = "76d98498-60a1-430c-ab76-b54a29b7a163";
const FEATURED_ROOMS_BUILDS: &[&str] = &["20250718"];
const MAX_BULK_ROOM_IDS: usize = 100;
const MAX_BOOST_COUNT_IDS: usize = 200;
const MAX_ROOM_NAME_LENGTH: usize = 32;
const DORM_ROOM_SETTING_KEY: &str = "dormRoomId";
const COACH_ACCOUNT_ID: i64 = 1;
const ROLE_NONE: i64 = 0;
const ROLE_HOST: i64 = 10;
const ROLE_MODERATOR: i64 = 20;
const ROLE_CONTRIBUTOR: i64 = 25;
const ROLE_COOWNER: i64 = 30;
const ROLE_CREATOR: i64 = 255;
const BUILD_PERMISSIONS: &[&str] = &[
    "CAN_USE_MAKER_PEN",
    "CAN_USE_ROOM_RESET_BUTTON",
    "CAN_USE_DELETE_ALL_BUTTON",
    "CAN_SAVE_INVENTIONS",
    "CAN_SPAWN_INVENTIONS",
    "CAN_USE_PLAY_GIZMOS_TOGGLE",
];

// ---------------------------------------------------------------------------
// Small JSON helpers: upstream room blobs are PascalCase, while the Rust seed
// rows use camelCase. Every read normalizes into the canonical client shape.
// ---------------------------------------------------------------------------

type Obj = Map<String, Value>;

fn pick<'a>(m: &'a Obj, keys: &[&str]) -> Option<&'a Value> {
    keys.iter().find_map(|k| m.get(*k))
}

fn as_i64(v: &Value) -> Option<i64> {
    match v {
        Value::Number(n) => n.as_i64().or_else(|| n.as_f64().map(|f| f as i64)),
        Value::String(s) => s.trim().parse().ok(),
        Value::Bool(b) => Some(if *b { 1 } else { 0 }),
        _ => None,
    }
}

fn as_bool(v: &Value) -> Option<bool> {
    match v {
        Value::Bool(b) => Some(*b),
        Value::Number(n) => Some(n.as_i64().unwrap_or(0) != 0),
        Value::String(s) => match s.trim().to_ascii_lowercase().as_str() {
            "true" | "1" => Some(true),
            "false" | "0" => Some(false),
            _ => None,
        },
        _ => None,
    }
}

fn as_string(v: &Value) -> Option<String> {
    match v {
        Value::String(s) => Some(s.clone()),
        Value::Number(n) => Some(n.to_string()),
        Value::Bool(b) => Some(b.to_string()),
        _ => None,
    }
}

fn pick_i64(m: &Obj, keys: &[&str]) -> Option<i64> {
    pick(m, keys).and_then(as_i64)
}

fn pick_bool(m: &Obj, keys: &[&str]) -> Option<bool> {
    pick(m, keys).and_then(as_bool)
}

fn pick_string(m: &Obj, keys: &[&str]) -> Option<String> {
    pick(m, keys).and_then(as_string)
}

fn normalize_tag(raw: &Value) -> Option<Value> {
    if let Some(s) = raw.as_str() {
        if s.trim().is_empty() {
            return None;
        }
        return Some(json!({
            "Tag": s.trim().to_string(),
            "Type": 0,
            "IsPrimaryGenre": false,
        }));
    }
    let m = raw.as_object()?;
    let tag = pick_string(m, &["Tag", "tag"])?;
    if tag.trim().is_empty() {
        return None;
    }
    Some(json!({
        "Tag": tag.trim().to_string(),
        "Type": pick_i64(m, &["Type", "type"]).unwrap_or(0),
        "IsPrimaryGenre": pick_bool(m, &["IsPrimaryGenre", "isPrimaryGenre"]).unwrap_or(false),
    }))
}

fn normalize_tags(raw: Option<&Value>) -> Vec<Value> {
    raw.and_then(Value::as_array)
        .map(|arr| arr.iter().filter_map(normalize_tag).collect())
        .unwrap_or_default()
}

fn normalize_subroom(raw: &Value, room_id: i64, fallback_cap: i64) -> Value {
    let mut m = raw.as_object().cloned().unwrap_or_default();
    let sub_id = pick_i64(&m, &["SubRoomId", "subRoomId", "id"])
        .unwrap_or_else(|| room_id.saturating_mul(100).saturating_add(1));
    let cap = pick_i64(&m, &["MaxPlayers", "maxPlayers"]).unwrap_or(fallback_cap);
    let scene = pick_string(&m, &["UnitySceneId", "unitySceneId"])
        .filter(|s| !s.is_empty())
        .unwrap_or_else(|| DEFAULT_SUBROOM_SCENE.to_string());
    let name = pick_string(&m, &["Name", "name"]).unwrap_or_else(|| "Home".to_string());
    let accessibility = pick_i64(&m, &["Accessibility", "accessibility"]).unwrap_or(1);
    let creator = pick(&m, &["CreatorAccountId", "creatorAccountId"])
        .cloned()
        .unwrap_or(Value::Null);
    let current_save = pick(&m, &["CurrentSave", "currentSave"])
        .cloned()
        .unwrap_or(Value::Null);
    m.insert("SubRoomId".into(), json!(sub_id));
    m.insert("RoomId".into(), json!(room_id));
    m.insert("CreatorAccountId".into(), creator);
    m.insert("UnitySceneId".into(), json!(scene));
    m.insert("Name".into(), json!(name));
    m.insert(
        "LastModeratedSaveModerationState".into(),
        json!(
            pick_i64(
                &m,
                &[
                    "LastModeratedSaveModerationState",
                    "lastModeratedSaveModerationState"
                ]
            )
            .unwrap_or(0)
        ),
    );
    m.insert(
        "IsSandbox".into(),
        json!(pick_bool(&m, &["IsSandbox", "isSandbox"]).unwrap_or(false)),
    );
    m.insert("MaxPlayers".into(), json!(cap));
    m.insert("Accessibility".into(), json!(accessibility));
    m.insert(
        "ShouldAutoStageSaves".into(),
        json!(pick_bool(&m, &["ShouldAutoStageSaves", "shouldAutoStageSaves"]).unwrap_or(false)),
    );
    m.insert(
        "StagedSubRoomDataSaveId".into(),
        pick(&m, &["StagedSubRoomDataSaveId", "stagedSubRoomDataSaveId"])
            .cloned()
            .unwrap_or(Value::Null),
    );
    m.insert("CurrentSave".into(), current_save);
    // Drop camelCase aliases so the served shape stays canonical.
    for key in [
        "subRoomId",
        "unitySceneId",
        "maxPlayers",
        "accessibility",
        "isSandbox",
    ] {
        m.remove(key);
    }
    Value::Object(m)
}

fn default_subroom(room_id: i64, cap: i64) -> Value {
    normalize_subroom(
        &json!({ "SubRoomId": room_id.saturating_mul(100).saturating_add(1) }),
        room_id,
        cap,
    )
}

fn room_id_of(room: &Value) -> i64 {
    room.as_object()
        .and_then(|m| pick_i64(m, &["RoomId", "roomId"]))
        .unwrap_or(0)
}

fn room_name_of(room: &Value) -> String {
    room.as_object()
        .and_then(|m| pick_string(m, &["Name", "name"]))
        .unwrap_or_default()
}

fn room_creator_of(room: &Value) -> i64 {
    room.as_object()
        .and_then(|m| pick_i64(m, &["CreatorAccountId", "creatorAccountId"]))
        .unwrap_or(0)
}

fn room_accessibility(room: &Value) -> i64 {
    let Some(m) = room.as_object() else { return 0 };
    if let Some(v) = pick_i64(m, &["Accessibility", "accessibility"]) {
        return v;
    }
    let dorm = pick_bool(m, &["IsDorm", "isDorm"]).unwrap_or(false);
    if let Some(public) = pick_bool(m, &["isPublic", "IsPublic"]) {
        return if public {
            1
        } else if dorm {
            0
        } else {
            2
        };
    }
    if dorm { 0 } else { 1 }
}

fn room_is_dorm(room: &Value) -> bool {
    room.as_object()
        .and_then(|m| pick_bool(m, &["IsDorm", "isDorm"]))
        .unwrap_or(false)
}

fn room_bool(room: &Value, pascal: &str, camel: &str, default: bool) -> bool {
    room.as_object()
        .and_then(|m| pick_bool(m, &[pascal, camel]))
        .unwrap_or(default)
}

fn room_tags(room: &Value) -> Vec<(String, i64)> {
    room.as_object()
        .and_then(|m| pick(m, &["Tags", "tags"]))
        .and_then(Value::as_array)
        .map(|arr| {
            arr.iter()
                .filter_map(|t| {
                    let m = t.as_object()?;
                    Some((
                        pick_string(m, &["Tag", "tag"])?.to_ascii_lowercase(),
                        pick_i64(m, &["Type", "type"]).unwrap_or(0),
                    ))
                })
                .collect()
        })
        .unwrap_or_default()
}

fn room_is_rro(room: &Value) -> bool {
    if let Some(m) = room.as_object() {
        if let Some(v) = pick_bool(m, &["IsRRO", "isRRO"]) {
            return v;
        }
    }
    room_tags(room).iter().any(|(t, _)| t == "rro")
}

fn room_roles(room: &Value) -> Vec<(i64, i64, Option<i64>)> {
    room.as_object()
        .and_then(|m| pick(m, &["Roles", "roles"]))
        .and_then(Value::as_array)
        .map(|arr| {
            arr.iter()
                .filter_map(|r| {
                    let m = r.as_object()?;
                    Some((
                        pick_i64(m, &["AccountId", "accountId"])?,
                        pick_i64(m, &["Role", "role"]).unwrap_or(0),
                        pick_i64(m, &["InvitedRole", "invitedRole"]),
                    ))
                })
                .collect()
        })
        .unwrap_or_default()
}

fn role_in(room: &Value, account_id: i64) -> i64 {
    if room_creator_of(room) == account_id {
        return ROLE_CREATOR;
    }
    room_roles(room)
        .into_iter()
        .filter(|(id, _, _)| *id == account_id)
        .map(|(_, role, _)| role)
        .max()
        .unwrap_or(ROLE_NONE)
}

fn can_manage(room: &Value, account_id: i64) -> bool {
    if room_creator_of(room) == account_id {
        return true;
    }
    room_roles(room)
        .into_iter()
        .any(|(id, role, _)| id == account_id && (role == ROLE_CREATOR || role == ROLE_COOWNER))
}

fn room_stat(room: &Value, key: &str) -> i64 {
    room.as_object()
        .and_then(|m| pick(m, &["Stats", "stats"]))
        .and_then(Value::as_object)
        .and_then(|s| s.get(key))
        .and_then(as_i64)
        .unwrap_or(0)
}

fn room_max_players(room: &Value) -> i64 {
    let mode = room
        .as_object()
        .and_then(|m| pick_i64(m, &["MaxPlayerCalculationMode", "maxPlayerCalculationMode"]))
        .unwrap_or(0);
    let stored = room
        .as_object()
        .and_then(|m| pick_i64(m, &["MaxPlayers", "maxPlayers"]))
        .unwrap_or(8);
    let subs: Vec<&Value> = room
        .as_object()
        .and_then(|m| pick(m, &["SubRooms", "subRooms"]))
        .and_then(Value::as_array)
        .map(|a| a.iter().collect())
        .unwrap_or_default();
    let capped: Vec<(i64, i64)> = subs
        .iter()
        .filter_map(|s| {
            let m = s.as_object()?;
            Some((
                pick_i64(m, &["MaxPlayers", "maxPlayers"])?,
                pick_i64(m, &["Accessibility", "accessibility"]).unwrap_or(0),
            ))
        })
        .collect();
    if capped.is_empty() {
        return stored;
    }
    let entry: Vec<i64> = capped
        .iter()
        .filter(|(_, a)| *a == 1)
        .map(|(c, _)| *c)
        .collect();
    let counted: Vec<i64> = if mode == 1 && !entry.is_empty() {
        entry
    } else {
        capped.iter().map(|(c, _)| *c).collect()
    };
    counted.into_iter().min().unwrap_or(stored)
}

/// Convert any stored room into the canonical PascalCase client DTO.
fn normalize_room(raw: Value, db_subrooms: Vec<Value>) -> Value {
    let mut m = raw.as_object().cloned().unwrap_or_default();
    let room_id = pick_i64(&m, &["RoomId", "roomId"]).unwrap_or(0);
    let dorm = pick_bool(&m, &["IsDorm", "isDorm"]).unwrap_or(false);
    let name = pick_string(&m, &["Name", "name"]).unwrap_or_else(|| format!("Room{room_id}"));
    let description = pick_string(&m, &["Description", "description"]).unwrap_or_default();
    let image_name = pick_string(&m, &["ImageName", "imageName"])
        .filter(|s| !s.is_empty())
        .unwrap_or_else(|| "RoomCard".to_string());
    let creator = pick_i64(&m, &["CreatorAccountId", "creatorAccountId"]).unwrap_or(0);
    let accessibility = if let Some(v) = pick_i64(&m, &["Accessibility", "accessibility"]) {
        v
    } else if let Some(public) = pick_bool(&m, &["isPublic", "IsPublic"]) {
        if public {
            1
        } else if dorm {
            0
        } else {
            2
        }
    } else if dorm {
        0
    } else {
        1
    };
    let publish_state = pick_i64(&m, &["PublishState", "publishState"]).unwrap_or_else(|| {
        if pick_bool(&m, &["isPublished", "IsPublished"]).unwrap_or(true) {
            2
        } else {
            0
        }
    });
    let created_at = pick_string(&m, &["CreatedAt", "createdAt"])
        .unwrap_or_else(|| "2023-01-01T00:00:00.000Z".to_string());
    let published_at =
        pick_string(&m, &["PublishedAt", "publishedAt"]).unwrap_or_else(|| created_at.clone());
    let tags = normalize_tags(pick(&m, &["Tags", "tags"]));

    let mut stats = pick(&m, &["Stats", "stats"])
        .and_then(Value::as_object)
        .cloned()
        .unwrap_or_default();
    for key in ["CheerCount", "FavoriteCount", "VisitorCount", "VisitCount"] {
        stats.entry(key.to_string()).or_insert(json!(0));
    }

    let mut subrooms: Vec<Value> = Vec::new();
    if let Some(arr) = pick(&m, &["SubRooms", "subRooms"]).and_then(Value::as_array) {
        if !arr.is_empty() {
            subrooms = arr
                .iter()
                .map(|s| {
                    normalize_subroom(
                        s,
                        room_id,
                        pick_i64(&m, &["MaxPlayers", "maxPlayers"]).unwrap_or(16),
                    )
                })
                .collect();
        }
    }
    if subrooms.is_empty() {
        subrooms = db_subrooms;
    }
    if subrooms.is_empty() {
        subrooms = vec![default_subroom(
            room_id,
            pick_i64(&m, &["MaxPlayers", "maxPlayers"]).unwrap_or(16),
        )];
    }

    let mut roles: Vec<Value> = Vec::new();
    if let Some(arr) = pick(&m, &["Roles", "roles"]).and_then(Value::as_array) {
        for r in arr {
            let Some(rm) = r.as_object() else { continue };
            let role = pick_i64(rm, &["Role", "role"]).unwrap_or(0);
            let invited = pick(&rm, &["InvitedRole", "invitedRole"])
                .cloned()
                .unwrap_or(Value::Null);
            // Pending invites (Role 0 with a non-null InvitedRole) are not served.
            if role == 0 && !invited.is_null() {
                continue;
            }
            let account_id = pick_i64(rm, &["AccountId", "accountId"]).unwrap_or(0);
            let last_changed = pick(rm, &["LastChangedByAccountId", "lastChangedByAccountId"])
                .cloned()
                .unwrap_or(Value::Null);
            roles.push(json!({
                "AccountId": account_id,
                "Role": role,
                "LastChangedByAccountId": last_changed,
                "InvitedRole": invited
            }));
        }
    }
    if creator != 0
        && !roles.iter().any(|r| {
            r.get("AccountId").and_then(as_i64) == Some(creator)
                && r.get("Role").and_then(as_i64) == Some(ROLE_CREATOR)
        })
    {
        roles.push(json!({
            "AccountId": creator,
            "Role": ROLE_CREATOR,
            "LastChangedByAccountId": Value::Null,
            "InvitedRole": ROLE_NONE
        }));
    }

    let mut loc = pick(&m, &["LocalizationContext", "localizationContext"])
        .and_then(Value::as_object)
        .cloned()
        .unwrap_or_default();
    loc.entry("TargetLocale".to_string()).or_insert(Value::Null);
    loc.entry("Scope".to_string()).or_insert(Value::Null);
    loc.entry("LocalizedFields".to_string())
        .or_insert_with(|| json!([]));

    let stored_max_players = pick_i64(&m, &["MaxPlayers", "maxPlayers"]).unwrap_or(16);
    let rro = pick_bool(&m, &["IsRRO", "isRRO"]).unwrap_or_else(|| {
        tags.iter().any(|t| {
            t.get("Tag")
                .and_then(Value::as_str)
                .map(|s| s.eq_ignore_ascii_case("rro"))
                .unwrap_or(false)
        })
    });

    m.insert("RoomId".into(), json!(room_id));
    m.insert("Name".into(), json!(name));
    m.insert("Description".into(), json!(description));
    m.insert("ImageName".into(), json!(image_name));
    m.insert(
        "WarningMask".into(),
        json!(pick_i64(&m, &["WarningMask", "warningMask"]).unwrap_or(0)),
    );
    m.insert(
        "CustomWarning".into(),
        pick(&m, &["CustomWarning", "customWarning"])
            .cloned()
            .unwrap_or(Value::Null),
    );
    m.insert("CreatorAccountId".into(), json!(creator));
    m.insert(
        "State".into(),
        json!(pick_i64(&m, &["State", "state"]).unwrap_or(0)),
    );
    m.insert("Accessibility".into(), json!(accessibility));
    m.insert("PublishState".into(), json!(publish_state));
    m.insert(
        "SupportsLevelVoting".into(),
        json!(pick_bool(&m, &["SupportsLevelVoting", "supportsLevelVoting"]).unwrap_or(false)),
    );
    m.insert("IsRRO".into(), json!(rro));
    m.insert(
        "IsRecRoomApproved".into(),
        json!(pick_bool(&m, &["IsRecRoomApproved", "isRecRoomApproved"]).unwrap_or(false)),
    );
    m.insert(
        "ExcludeFromLists".into(),
        json!(pick_bool(&m, &["ExcludeFromLists", "excludeFromLists"]).unwrap_or(false)),
    );
    m.insert(
        "ExcludeFromSearch".into(),
        json!(pick_bool(&m, &["ExcludeFromSearch", "excludeFromSearch"]).unwrap_or(false)),
    );
    for (key, camel, default) in [
        ("SupportsScreens", "supportsScreens", true),
        ("SupportsWalkVR", "supportsWalkVR", true),
        ("SupportsTeleportVR", "supportsTeleportVR", true),
        ("SupportsVRLow", "supportsVRLow", true),
        ("SupportsQuest2", "supportsQuest2", true),
        ("SupportsMobile", "supportsMobile", true),
        ("SupportsJuniors", "supportsJuniors", true),
        ("CloningAllowed", "cloningAllowed", true),
        ("DisableMicAutoMute", "disableMicAutoMute", false),
        ("DisableRoomComments", "disableRoomComments", false),
        ("EncryptVoiceChat", "encryptVoiceChat", false),
        ("ToxmodEnabled", "toxmodEnabled", false),
        ("LoadScreenLocked", "loadScreenLocked", false),
        ("AutoLocalizeRoom", "autoLocalizeRoom", false),
        ("IsPlacePlay", "isPlacePlay", false),
        ("IsJuniorCreated", "isJuniorCreated", false),
        (
            "IsDeveloperOwned",
            "isDeveloperOwned",
            creator == COACH_ACCOUNT_ID,
        ),
    ] {
        let value = pick_bool(&m, &[key, camel]).unwrap_or(default);
        m.insert(key.to_string(), json!(value));
    }
    m.insert(
        "MinLevel".into(),
        json!(pick_i64(&m, &["MinLevel", "minLevel"]).unwrap_or(0)),
    );
    m.insert(
        "AgeRating".into(),
        json!(pick_i64(&m, &["AgeRating", "ageRating"]).unwrap_or(0)),
    );
    m.insert("CreatedAt".into(), json!(created_at));
    m.insert("PublishedAt".into(), json!(published_at));
    m.insert(
        "BecameRRStudioRoomAt".into(),
        pick(&m, &["BecameRRStudioRoomAt", "becameRRStudioRoomAt"])
            .cloned()
            .unwrap_or(Value::Null),
    );
    m.insert("Stats".into(), Value::Object(stats));
    m.insert(
        "BoostCount".into(),
        json!(pick_i64(&m, &["BoostCount", "boostCount"]).unwrap_or(0)),
    );
    m.insert(
        "CurrentSnapshotId".into(),
        pick(&m, &["CurrentSnapshotId", "currentSnapshotId"])
            .cloned()
            .unwrap_or(Value::Null),
    );
    m.insert(
        "CCU".into(),
        pick(&m, &["CCU", "ccu"]).cloned().unwrap_or(Value::Null),
    );
    m.insert(
        "RankingContext".into(),
        pick(&m, &["RankingContext", "rankingContext"])
            .cloned()
            .unwrap_or(Value::Null),
    );
    m.insert("IsDorm".into(), json!(dorm));
    m.insert(
        "MaxPlayerCalculationMode".into(),
        json!(
            pick_i64(
                &m,
                &["MaxPlayerCalculationMode", "maxPlayerCalculationMode"]
            )
            .unwrap_or(0)
        ),
    );
    m.insert("MaxPlayers".into(), json!(stored_max_players));
    m.insert(
        "UgcVersion".into(),
        json!(pick_i64(&m, &["UgcVersion", "ugcVersion"]).unwrap_or(1)),
    );
    m.insert(
        "PersistenceVersion".into(),
        json!(pick_i64(&m, &["PersistenceVersion", "persistenceVersion"]).unwrap_or(0)),
    );
    m.insert(
        "UgcSubVersion".into(),
        pick(&m, &["UgcSubVersion", "ugcSubVersion"])
            .cloned()
            .unwrap_or(Value::Null),
    );
    m.insert(
        "MinUgcSubVersion".into(),
        pick(&m, &["MinUgcSubVersion", "minUgcSubVersion"])
            .cloned()
            .unwrap_or(Value::Null),
    );
    m.insert("LocalizationContext".into(), Value::Object(loc));
    m.insert(
        "RankedEntityId".into(),
        json!(pick_string(&m, &["RankedEntityId", "rankedEntityId"]).unwrap_or_default()),
    );
    m.insert("SubRooms".into(), Value::Array(subrooms));
    m.insert("Roles".into(), Value::Array(roles));
    m.insert("Tags".into(), Value::Array(tags));
    m.insert(
        "PromoImages".into(),
        pick(&m, &["PromoImages", "promoImages"])
            .cloned()
            .unwrap_or_else(|| json!([])),
    );
    m.insert(
        "PromoExternalContent".into(),
        pick(&m, &["PromoExternalContent", "promoExternalContent"])
            .cloned()
            .unwrap_or_else(|| json!([])),
    );
    m.insert(
        "LoadScreens".into(),
        pick(&m, &["LoadScreens", "loadScreens"])
            .cloned()
            .unwrap_or_else(|| json!([])),
    );
    m.insert("RestrictedCircuitsAllowListNames".into(), json!([]));
    // Compatibility aliases from the seed rows are no longer needed.
    m.remove("FriendlyName");
    m.remove("earningsDistribution");
    m.remove("tags");
    m.remove("subRooms");
    Value::Object(m)
}

fn serve_room(room: Value) -> Value {
    let mut room = normalize_room(room, Vec::new());
    let max_players = room_max_players(&room);
    if let Some(m) = room.as_object_mut() {
        m.insert("MaxPlayers".into(), json!(max_players));
        m.insert(
            "PublishStateAvailability".into(),
            json!({
                "CanSaveAsBeta": true,
                "CanSaveAsUpdate": true,
                "AvailableUpdateTokenCount": 99,
                "NextAvailableUpdateDateTimeUtc": "2026-10-22T00:00:00Z",
            }),
        );
    }
    room
}

fn serve_rooms(rooms: Vec<Value>) -> Vec<Value> {
    rooms.into_iter().map(serve_room).collect()
}

fn json_status(status: StatusCode, value: Value) -> ApiResult {
    Ok((status, Json(value)).into_response())
}

fn bad_request(message: impl Into<String>) -> ApiResult {
    Err(ApiError::bad_request(message))
}

fn room_envelope(value: Option<Value>, error: &str) -> Value {
    json!({
        "success": error.is_empty(),
        "error": error,
        "value": value.map(serve_room),
    })
}

fn room_result(success: bool, error_id: Option<&str>, error: Option<&str>) -> Value {
    json!({
        "Success": success,
        "Value": null,
        "ErrorId": error_id,
        "Error": error,
    })
}

fn result_envelope(success: bool, error: Option<&str>) -> Value {
    json!({ "Success": success, "Error": error, "error_id": null })
}

fn room_name_rejection(name: &str) -> Option<String> {
    if name.len() > MAX_ROOM_NAME_LENGTH {
        return Some(format!(
            "Your room name can be at most {MAX_ROOM_NAME_LENGTH} characters."
        ));
    }
    if !name
        .chars()
        .all(|c| c.is_ascii_alphanumeric() || matches!(c, '_' | '-' | ','))
    {
        return Some(
            "Your room name can only contain letters, numbers, dashes, underscores and commas."
                .into(),
        );
    }
    None
}

// ---------------------------------------------------------------------------
// Database helpers
// ---------------------------------------------------------------------------

fn load_subrooms_from_table(
    conn: &Connection,
    room_id: i64,
    fallback_cap: i64,
) -> rusqlite::Result<Vec<Value>> {
    let mut stmt =
        conn.prepare("SELECT data FROM subrooms WHERE room_id = ?1 ORDER BY subroom_id ASC")?;
    let rows = stmt.query_map(params![room_id], |row| row.get::<_, String>(0))?;
    let mut out = Vec::new();
    for row in rows {
        if let Ok(value) = serde_json::from_str::<Value>(&row?) {
            out.push(normalize_subroom(&value, room_id, fallback_cap));
        }
    }
    Ok(out)
}

fn load_room(conn: &Connection, room_id: i64) -> Result<Option<Value>, ApiError> {
    let data: Option<String> = conn
        .query_row(
            "SELECT data FROM rooms WHERE room_id = ?1",
            params![room_id],
            |row| row.get(0),
        )
        .optional()?;
    let Some(data) = data else { return Ok(None) };
    let raw: Value = serde_json::from_str(&data)?;
    let cap = raw
        .as_object()
        .and_then(|m| pick_i64(m, &["MaxPlayers", "maxPlayers"]))
        .unwrap_or(16);
    let subs = load_subrooms_from_table(conn, room_id, cap)?;
    Ok(Some(serve_room(normalize_room(raw, subs))))
}

fn load_all_rooms(conn: &Connection) -> Result<Vec<Value>, ApiError> {
    let mut stmt = conn.prepare("SELECT data FROM rooms ORDER BY room_id ASC")?;
    let rows = stmt.query_map([], |row| row.get::<_, String>(0))?;
    let mut out = Vec::new();
    for row in rows {
        let raw: Value = serde_json::from_str(&row?)?;
        let id = room_id_of(&raw);
        let cap = raw
            .as_object()
            .and_then(|m| pick_i64(m, &["MaxPlayers", "maxPlayers"]))
            .unwrap_or(16);
        let subs = load_subrooms_from_table(conn, id, cap)?;
        out.push(serve_room(normalize_room(raw, subs)));
    }
    Ok(out)
}

fn save_room(conn: &Connection, room: &Value) -> Result<(), ApiError> {
    let id = room_id_of(room);
    if id <= 0 {
        return Err(ApiError::internal("room has no id"));
    }
    let changed = conn.execute(
        "UPDATE rooms SET data = ?2 WHERE room_id = ?1",
        params![id, serde_json::to_string(room)?],
    )?;
    if changed == 0 {
        conn.execute(
            "INSERT INTO rooms (room_id, data) VALUES (?1, ?2)",
            params![id, serde_json::to_string(room)?],
        )?;
    }
    Ok(())
}

fn next_room_id(conn: &Connection) -> Result<i64, ApiError> {
    let next: i64 = conn.query_row(
        "SELECT COALESCE(MAX(room_id), 1) + 1 FROM rooms",
        [],
        |row| row.get(0),
    )?;
    Ok(next.max(5))
}

fn next_subroom_id(conn: &Connection, rooms: &[Value]) -> i64 {
    let mut max_id = 100i64;
    for room in rooms {
        if let Some(arr) = room.get("SubRooms").and_then(Value::as_array) {
            for sub in arr {
                if let Some(id) = sub.get("SubRoomId").and_then(as_i64) {
                    max_id = max_id.max(id);
                }
            }
        }
    }
    if let Ok(id) = conn.query_row(
        "SELECT COALESCE(MAX(subroom_id), 0) FROM subrooms",
        [],
        |row| row.get::<_, i64>(0),
    ) {
        max_id = max_id.max(id);
    }
    max_id + 1
}

fn find_room_by_name(rooms: &[Value], name: &str) -> Option<Value> {
    let q = name.trim().to_lowercase();
    rooms
        .iter()
        .find(|r| room_name_of(r).to_lowercase() == q)
        .cloned()
}

fn ensure_rooms_schema(conn: &Connection) -> rusqlite::Result<()> {
    conn.execute_batch(
        r#"
        CREATE TABLE IF NOT EXISTS subroom_permissions (
            room_id INTEGER NOT NULL,
            subroom_id INTEGER NOT NULL,
            data TEXT NOT NULL,
            PRIMARY KEY (room_id, subroom_id)
        );
        CREATE TABLE IF NOT EXISTS subroom_saves (
            save_id INTEGER PRIMARY KEY AUTOINCREMENT,
            room_id INTEGER NOT NULL,
            subroom_id INTEGER NOT NULL,
            data TEXT NOT NULL,
            created_at INTEGER NOT NULL
        );
        CREATE TABLE IF NOT EXISTS room_boosts (
            room_id INTEGER NOT NULL,
            account_id INTEGER NOT NULL,
            units INTEGER NOT NULL,
            updated_at INTEGER NOT NULL,
            PRIMARY KEY (room_id, account_id)
        );
        "#,
    )
}

fn parse_body(headers: &HeaderMap, body: &Bytes) -> Result<Vec<(String, String)>, ApiError> {
    parse_form_like(
        headers
            .get(header::CONTENT_TYPE)
            .and_then(|v| v.to_str().ok()),
        body,
    )
}

async fn account_id(state: &AppState, headers: &HeaderMap) -> Result<i64, ApiError> {
    Ok(require_account(state, headers).await?.account_id)
}

fn claims(state: &AppState, headers: &HeaderMap) -> Option<crate::auth::TokenClaims> {
    optional_claims(state, headers)
}

fn caller_is_staff(state: &AppState, headers: &HeaderMap) -> bool {
    claims(state, headers)
        .map(|c| c.is_staff())
        .unwrap_or(false)
}

fn caller_is_developer(state: &AppState, headers: &HeaderMap) -> bool {
    claims(state, headers)
        .map(|c| c.has_role("developer") || c.has_role("admin"))
        .unwrap_or(false)
}

fn page_params(uri: &Uri) -> (usize, usize) {
    let skip = query_get(uri.query(), "skip")
        .and_then(|v| v.parse::<i64>().ok())
        .unwrap_or(0)
        .max(0) as usize;
    let take = query_get(uri.query(), "take")
        .and_then(|v| v.parse::<i64>().ok())
        .unwrap_or(100)
        .clamp(0, 500) as usize;
    (skip, take)
}

fn all_ids(value: &str) -> Vec<i64> {
    value
        .split(',')
        .filter_map(|s| s.trim().parse::<i64>().ok())
        .collect()
}

fn live_counts(conn: &Connection) -> HashMap<i64, i64> {
    let mut counts: HashMap<i64, i64> = HashMap::new();
    let Ok(mut stmt) = conn.prepare("SELECT data FROM presence") else {
        return counts;
    };
    let Ok(rows) = stmt.query_map([], |row| row.get::<_, String>(0)) else {
        return counts;
    };
    let now = now_secs();
    for row in rows.flatten() {
        let Ok(value) = serde_json::from_str::<Value>(&row) else {
            continue;
        };
        if value
            .get("expiresAt")
            .and_then(as_i64)
            .map(|e| e < now)
            .unwrap_or(false)
        {
            continue;
        }
        let room_id = value
            .get("roomInstance")
            .and_then(Value::as_object)
            .and_then(|ri| ri.get("roomId"))
            .and_then(as_i64)
            .or_else(|| value.get("roomId").and_then(as_i64));
        if let Some(id) = room_id {
            *counts.entry(id).or_insert(0) += 1;
        }
    }
    counts
}

fn hot_score(room: &Value) -> i64 {
    room_stat(room, "CheerCount")
        + room_stat(room, "FavoriteCount") * 2
        + room_stat(room, "VisitorCount")
        + room_stat(room, "VisitCount") / 5
}

fn is_listable(room: &Value) -> bool {
    room_accessibility(room) == 1
        && !room_is_dorm(room)
        && !room_bool(room, "ExcludeFromLists", "excludeFromLists", false)
}

fn is_searchable(room: &Value) -> bool {
    room_accessibility(room) == 1
        && !room_is_dorm(room)
        && !room_bool(room, "ExcludeFromSearch", "excludeFromSearch", false)
}

fn presence_info(conn: &Connection, account_id: i64) -> Option<(i64, i64, i64)> {
    let data: Option<String> = conn
        .query_row(
            "SELECT data FROM presence WHERE account_id = ?1",
            params![account_id],
            |row| row.get(0),
        )
        .optional()
        .ok()
        .flatten();
    let value: Value = serde_json::from_str(&data?).ok()?;
    if value
        .get("expiresAt")
        .and_then(as_i64)
        .map(|e| e < now_secs())
        .unwrap_or(false)
    {
        return None;
    }
    let ri = value.get("roomInstance").and_then(Value::as_object);
    let room_id = ri
        .and_then(|ri| ri.get("roomId"))
        .and_then(as_i64)
        .or_else(|| value.get("roomId").and_then(as_i64))?;
    let subroom_id = ri
        .and_then(|ri| ri.get("subRoomId"))
        .and_then(as_i64)
        .unwrap_or(0);
    let instance_id = ri
        .and_then(|ri| ri.get("roomInstanceId"))
        .and_then(as_i64)
        .unwrap_or(0);
    Some((room_id, subroom_id, instance_id))
}

fn presence_room_id(conn: &Connection, account_id: i64) -> Option<i64> {
    presence_info(conn, account_id).map(|(room_id, _, _)| room_id)
}

fn has_friend_in_room(conn: &Connection, account_id: i64, room_id: i64) -> bool {
    let Ok(mut stmt) = conn.prepare(
        "SELECT other_account_id FROM relationships WHERE account_id = ?1 AND relationship_type = 3
         UNION SELECT account_id FROM relationships WHERE other_account_id = ?1 AND relationship_type = 3",
    ) else {
        return false;
    };
    let Ok(rows) = stmt.query_map(params![account_id], |row| row.get::<_, i64>(0)) else {
        return false;
    };
    for friend in rows.flatten() {
        if presence_room_id(conn, friend) == Some(room_id) {
            return true;
        }
    }
    false
}

fn can_see_room(conn: &Connection, state: &AppState, headers: &HeaderMap, room: &Value) -> bool {
    let access = room_accessibility(room);
    if access == 1 || access == 2 {
        return true;
    }
    let caller = claims(state, headers);
    let account = caller.as_ref().and_then(|c| c.account_id());
    if let Some(id) = account {
        if room_creator_of(room) == id || role_in(room, id) != ROLE_NONE {
            return true;
        }
        if presence_room_id(conn, id) == Some(room_id_of(room)) {
            return true;
        }
    }
    if caller.as_ref().map(|c| c.is_staff()).unwrap_or(false) {
        return true;
    }
    let Some(id) = account else { return false };
    let invited = conn
        .query_row(
            "SELECT EXISTS(SELECT 1 FROM kv_store WHERE ns = 'room_invites' AND key = ?1 || ':' || ?2)",
            params![id, room_id_of(room)],
            |row| row.get::<_, i64>(0),
        )
        .unwrap_or(0)
        == 1;
    invited || has_friend_in_room(conn, id, room_id_of(room))
}

// ---------------------------------------------------------------------------
// Handlers: health, discovery, feeds, lookups
// ---------------------------------------------------------------------------

async fn health() -> Json<Value> {
    Json(json!({ "service": "rooms", "status": "ok" }))
}

async fn room_lookup(State(state): State<AppState>, headers: HeaderMap, uri: Uri) -> ApiResult {
    let id_param = query_get(uri.query(), "id");
    let name_param = query_get(uri.query(), "name");
    if id_param.is_none() && name_param.is_none() {
        return json_status(
            StatusCode::BAD_REQUEST,
            json!("Either 'id' or 'name' query parameter is required"),
        );
    }
    let include_null = query_get(uri.query(), "include").as_deref() == Some("525581");
    let empty = if include_null { Value::Null } else { json!({}) };
    let conn = state.db.lock().await;
    if let Some(idp) = id_param {
        let id = first_int(&idp);
        let room = match id {
            Some(id) => load_room(&conn, id)?,
            None => None,
        };
        return json_status(StatusCode::OK, room.unwrap_or(empty));
    }
    let name = name_param.unwrap_or_default();
    let rooms = load_all_rooms(&conn)?;
    let found = find_room_by_name(&rooms, &name);
    let visible = found.filter(|r| can_see_room(&conn, &state, &headers, r));
    json_status(StatusCode::OK, visible.unwrap_or(empty))
}

fn first_int(value: &str) -> Option<i64> {
    value.split(',').find_map(|s| s.trim().parse::<i64>().ok())
}

async fn room_search(State(state): State<AppState>, uri: Uri) -> ApiResult {
    let query = query_get(uri.query(), "query")
        .unwrap_or_default()
        .trim()
        .to_lowercase();
    let (skip, take) = page_params(&uri);
    if query.is_empty() {
        return json_status(StatusCode::OK, json!({ "Results": [], "TotalResults": 0 }));
    }
    let terms: Vec<&str> = query
        .split(|c: char| c.is_whitespace() || c == '+')
        .filter(|t| !t.is_empty())
        .collect();
    let conn = state.db.lock().await;
    let rooms = load_all_rooms(&conn)?;
    let mut matches: Vec<Value> = Vec::new();
    for room in rooms.into_iter().filter(is_searchable) {
        let name = room_name_of(&room).to_lowercase();
        let tags = room_tags(&room);
        let mut ok = true;
        for term in &terms {
            if let Some(tag) = term.strip_prefix('#') {
                let tag = if tag == "recroomoriginal" { "rro" } else { tag };
                if tag == "community" {
                    if room_creator_of(&room) == COACH_ACCOUNT_ID {
                        ok = false;
                    }
                    continue;
                }
                if !tags.iter().any(|(t, _)| t == tag) {
                    ok = false;
                    break;
                }
            } else if !name.contains(term) {
                ok = false;
                break;
            }
        }
        if ok {
            matches.push(room);
        }
    }
    matches.sort_by_key(room_id_of);
    let total = matches.len();
    let page = matches.into_iter().skip(skip).take(take).collect();
    json_status(
        StatusCode::OK,
        json!({ "Results": serve_rooms(page), "TotalResults": total }),
    )
}

async fn room_search_name(State(state): State<AppState>, uri: Uri) -> ApiResult {
    let query = query_get(uri.query(), "query")
        .unwrap_or_default()
        .trim()
        .to_lowercase();
    let take = query_get(uri.query(), "take")
        .and_then(|v| v.parse::<i64>().ok())
        .unwrap_or(10)
        .clamp(1, 10) as usize;
    if query.is_empty() || query == "%" {
        return json_status(StatusCode::OK, json!([]));
    }
    let conn = state.db.lock().await;
    let rooms = load_all_rooms(&conn)?;
    let mut matched: Vec<Value> = rooms
        .into_iter()
        .filter(is_searchable)
        .filter(|r| room_name_of(r).to_lowercase().starts_with(&query))
        .collect();
    matched.sort_by(|a, b| {
        room_name_of(a)
            .to_lowercase()
            .cmp(&room_name_of(b).to_lowercase())
    });
    matched.truncate(take);
    json_status(StatusCode::OK, json!(serve_rooms(matched)))
}

async fn room_autocomplete(State(state): State<AppState>, uri: Uri) -> ApiResult {
    let query = query_get(uri.query(), "query")
        .unwrap_or_default()
        .trim()
        .to_lowercase();
    let take = query_get(uri.query(), "take")
        .and_then(|v| v.parse::<i64>().ok())
        .unwrap_or(10)
        .clamp(0, 50) as usize;
    if query.is_empty() || take == 0 {
        return json_status(StatusCode::OK, json!([]));
    }
    let conn = state.db.lock().await;
    let rooms = load_all_rooms(&conn)?;
    let tags_only = query.starts_with('#');
    let needle = if tags_only {
        query.trim_start_matches('#')
    } else {
        query.as_str()
    };
    let mut candidates: Vec<(u8, bool, String)> = Vec::new(); // kind (0 name, 1 tag), starts-with, text
    if !tags_only {
        for room in rooms.iter().filter(|r| is_searchable(r)) {
            let name = room_name_of(room);
            let lower = name.to_lowercase();
            if lower.contains(needle) {
                candidates.push((0, lower.starts_with(needle), name));
            }
        }
    }
    for room in rooms.iter().filter(|r| is_searchable(r)) {
        for (tag, _) in room_tags(room) {
            if tag.contains(needle) {
                candidates.push((1, tag.starts_with(needle), format!("#{tag}")));
            }
        }
    }
    candidates.sort_by(|(ka, sa, a), (kb, sb, b)| {
        ka.cmp(kb)
            .then(sb.cmp(sa))
            .then(a.to_lowercase().cmp(&b.to_lowercase()))
    });
    let mut seen = HashSet::new();
    let mut out = Vec::new();
    for (_, _, suggestion) in candidates {
        let key = suggestion.to_lowercase();
        if seen.insert(key) {
            out.push(suggestion);
            if out.len() >= take {
                break;
            }
        }
    }
    json_status(StatusCode::OK, json!(out))
}

async fn room_hot(State(state): State<AppState>, uri: Uri) -> ApiResult {
    let tag = query_get(uri.query(), "tag")
        .unwrap_or_default()
        .trim()
        .to_ascii_lowercase();
    let tag = if tag == "recroomoriginal" {
        "rro".to_string()
    } else {
        tag
    };
    let (skip, take) = page_params(&uri);
    let conn = state.db.lock().await;
    let rooms = load_all_rooms(&conn)?;
    let counts = live_counts(&conn);
    let mut matched: Vec<Value> = rooms.into_iter().filter(is_listable).collect();
    if tag == "new" {
        matched.retain(|r| !room_is_rro(r));
        matched.sort_by(|a, b| {
            let ca = a.get("CreatedAt").and_then(as_string).unwrap_or_default();
            let cb = b.get("CreatedAt").and_then(as_string).unwrap_or_default();
            cb.cmp(&ca).then(room_id_of(b).cmp(&room_id_of(a)))
        });
    } else {
        if tag == "community" {
            matched.retain(|r| room_creator_of(r) != COACH_ACCOUNT_ID);
        } else if !tag.is_empty() {
            matched.retain(|r| {
                room_tags(r)
                    .iter()
                    .any(|(t, ty)| *t == tag && if tag == "rro" { *ty == 2 } else { true })
            });
        }
        matched.sort_by(|a, b| {
            let pa = counts.get(&room_id_of(a)).copied().unwrap_or(0);
            let pb = counts.get(&room_id_of(b)).copied().unwrap_or(0);
            pb.cmp(&pa)
                .then(hot_score(b).cmp(&hot_score(a)))
                .then(room_id_of(a).cmp(&room_id_of(b)))
        });
    }
    let total = matched.len();
    let page = matched.into_iter().skip(skip).take(take).collect();
    json_status(
        StatusCode::OK,
        json!({ "Results": serve_rooms(page), "TotalResults": total }),
    )
}

async fn room_curated_playlists() -> ApiResult {
    json_status(StatusCode::OK, json!([]))
}

async fn room_rising(State(state): State<AppState>, uri: Uri) -> ApiResult {
    let (skip, take) = page_params(&uri);
    let conn = state.db.lock().await;
    let rooms = load_all_rooms(&conn)?;
    let counts = live_counts(&conn);
    let mut matched: Vec<Value> = rooms
        .into_iter()
        .filter(is_listable)
        .filter(|r| counts.get(&room_id_of(r)).copied().unwrap_or(0) > 0)
        .collect();
    matched.sort_by(|a, b| {
        let pa = counts.get(&room_id_of(a)).copied().unwrap_or(0);
        let pb = counts.get(&room_id_of(b)).copied().unwrap_or(0);
        pb.cmp(&pa)
            .then(hot_score(b).cmp(&hot_score(a)))
            .then(room_id_of(a).cmp(&room_id_of(b)))
    });
    let total = matched.len();
    let page = matched.into_iter().skip(skip).take(take).collect();
    json_status(
        StatusCode::OK,
        json!({ "Results": serve_rooms(page), "TotalResults": total }),
    )
}

async fn room_base(State(state): State<AppState>, uri: Uri) -> ApiResult {
    let (skip, take) = page_params(&uri);
    let conn = state.db.lock().await;
    let rooms = load_all_rooms(&conn)?;
    let page: Vec<Value> = rooms
        .into_iter()
        .filter(|r| room_tags(r).iter().any(|(t, _)| t == "base"))
        .skip(skip)
        .take(take)
        .collect();
    json_status(StatusCode::OK, json!(serve_rooms(page)))
}

async fn room_recommendations(State(state): State<AppState>, uri: Uri) -> ApiResult {
    let (skip, take) = page_params(&uri);
    let conn = state.db.lock().await;
    let rooms = load_all_rooms(&conn)?;
    let mut matched: Vec<Value> = rooms.into_iter().filter(is_listable).collect();
    matched.sort_by(|a, b| {
        hot_score(b)
            .cmp(&hot_score(a))
            .then(room_id_of(a).cmp(&room_id_of(b)))
    });
    let page: Vec<Value> = matched.into_iter().skip(skip).take(take).collect();
    json_status(StatusCode::OK, json!(serve_rooms(page)))
}

async fn featured_rooms(State(state): State<AppState>, headers: HeaderMap) -> ApiResult {
    let Some(claims) = claims(&state, &headers) else {
        return Err(ApiError::unauthorized());
    };
    let build = claims.build();
    if !FEATURED_ROOMS_BUILDS.contains(&build.as_str()) {
        return Err(ApiError::not_found("not_found"));
    }
    let conn = state.db.lock().await;
    let mut rooms: Vec<Value> = load_all_rooms(&conn)?
        .into_iter()
        .filter(is_listable)
        .collect();
    use rand::seq::SliceRandom;
    rooms.shuffle(&mut rand::rng());
    rooms.truncate(10);
    let featured: Vec<Value> = rooms
        .into_iter()
        .map(|r| {
            json!({
                "RoomId": room_id_of(&r),
                "RoomName": room_name_of(&r),
                "ImageName": r.get("ImageName").cloned().unwrap_or_else(|| json!("")),
                "IsRecRoomApproved": r.get("IsRecRoomApproved").cloned().unwrap_or(json!(false)),
                "ExcludeFromLists": r.get("ExcludeFromLists").cloned().unwrap_or(json!(false)),
                "ExcludeFromSearch": r.get("ExcludeFromSearch").cloned().unwrap_or(json!(false)),
            })
        })
        .collect();
    json_status(
        StatusCode::OK,
        json!({
            "FeaturedRoomGroupId": 1,
            "name": "Featured Rooms",
            "StartAt": "2023-01-01T00:00:00.000Z",
            "EndAt": "2035-01-01T00:00:00.000Z",
            "Rooms": featured,
        }),
    )
}

async fn rooms_bulk_get(State(state): State<AppState>, headers: HeaderMap, uri: Uri) -> ApiResult {
    let id_params = query_pairs(uri.query())
        .into_iter()
        .filter(|(k, _)| k.eq_ignore_ascii_case("id"))
        .map(|(_, v)| v)
        .collect::<Vec<_>>();
    let name_param = query_get(uri.query(), "name");
    if id_params.is_empty() && name_param.is_none() {
        return json_status(
            StatusCode::BAD_REQUEST,
            json!("Either 'id' or 'name' query parameter is required"),
        );
    }
    let exclude_private = query_get(uri.query(), "excludePrivateRooms")
        .map(|v| v.eq_ignore_ascii_case("true"))
        .unwrap_or(false);
    let conn = state.db.lock().await;
    if !id_params.is_empty() {
        let ids: Vec<i64> = id_params.iter().flat_map(|v| all_ids(v)).collect();
        if ids.len() > MAX_BULK_ROOM_IDS {
            return json_status(StatusCode::BAD_REQUEST, json!({ "error": "Too many ids." }));
        }
        let mut out = Vec::new();
        for id in ids {
            if let Some(room) = load_room(&conn, id)? {
                if !exclude_private || room_accessibility(&room) == 1 {
                    out.push(room);
                }
            }
        }
        return json_status(StatusCode::OK, json!(serve_rooms(out)));
    }
    let rooms = load_all_rooms(&conn)?;
    let room = find_room_by_name(&rooms, &name_param.unwrap_or_default())
        .filter(|r| can_see_room(&conn, &state, &headers, r));
    json_status(
        StatusCode::OK,
        json!(room.map(|r| vec![serve_room(r)]).unwrap_or_default()),
    )
}

async fn rooms_bulk_post(
    State(state): State<AppState>,
    headers: HeaderMap,
    uri: Uri,
    body: Bytes,
) -> ApiResult {
    let fields = parse_body(&headers, &body)?;
    let mut ids: Vec<i64> = form_all(&fields, "id")
        .iter()
        .flat_map(|v| all_ids(v))
        .collect();
    if ids.is_empty() {
        ids = query_pairs(uri.query())
            .into_iter()
            .filter(|(k, _)| k.eq_ignore_ascii_case("id"))
            .flat_map(|(_, v)| all_ids(&v))
            .collect();
    }
    if ids.len() > MAX_BULK_ROOM_IDS {
        return json_status(StatusCode::BAD_REQUEST, json!({ "error": "Too many ids." }));
    }
    let exclude_private = form_first(&fields, "excludePrivateRooms")
        .map(|v| v.eq_ignore_ascii_case("true"))
        .unwrap_or(false);
    let conn = state.db.lock().await;
    let mut out = Vec::new();
    for id in ids {
        if let Some(room) = load_room(&conn, id)? {
            if !exclude_private || room_accessibility(&room) == 1 {
                out.push(room);
            }
        }
    }
    json_status(StatusCode::OK, json!(serve_rooms(out)))
}

async fn room_get(
    State(state): State<AppState>,
    headers: HeaderMap,
    Path(room_id): Path<i64>,
) -> ApiResult {
    let conn = state.db.lock().await;
    let Some(room) = load_room(&conn, room_id)? else {
        return Err(ApiError::not_found("This room does not exist!"));
    };
    if !can_see_room(&conn, &state, &headers, &room) {
        return Err(ApiError::not_found("This room does not exist!"));
    }
    json_status(StatusCode::OK, room)
}

// ---------------------------------------------------------------------------
// Handlers: my rooms and dorm
// ---------------------------------------------------------------------------

async fn rooms_created_by_me(State(state): State<AppState>, headers: HeaderMap) -> ApiResult {
    let id = account_id(&state, &headers).await?;
    let conn = state.db.lock().await;
    let rooms: Vec<Value> = load_all_rooms(&conn)?
        .into_iter()
        .filter(|r| room_creator_of(r) == id)
        .collect();
    json_status(StatusCode::OK, json!(serve_rooms(rooms)))
}

async fn rooms_owned_by_me(State(state): State<AppState>, headers: HeaderMap) -> ApiResult {
    let id = account_id(&state, &headers).await?;
    let conn = state.db.lock().await;
    let rooms: Vec<Value> = load_all_rooms(&conn)?
        .into_iter()
        .filter(|r| !room_is_dorm(r) && can_manage(r, id))
        .collect();
    json_status(StatusCode::OK, json!(serve_rooms(rooms)))
}

async fn rooms_contributed_by_me(State(state): State<AppState>, headers: HeaderMap) -> ApiResult {
    let id = account_id(&state, &headers).await?;
    let conn = state.db.lock().await;
    let rooms: Vec<Value> = load_all_rooms(&conn)?
        .into_iter()
        .filter(|r| {
            room_creator_of(r) == id
                || room_roles(r)
                    .into_iter()
                    .any(|(acc, role, _)| acc == id && role != ROLE_NONE)
        })
        .collect();
    json_status(StatusCode::OK, json!(serve_rooms(rooms)))
}

async fn rooms_owned_by_account(
    State(state): State<AppState>,
    Path(account_id): Path<i64>,
) -> ApiResult {
    let conn = state.db.lock().await;
    let rooms: Vec<Value> = load_all_rooms(&conn)?
        .into_iter()
        .filter(|r| room_creator_of(r) == account_id && room_accessibility(r) == 1)
        .collect();
    json_status(StatusCode::OK, json!(serve_rooms(rooms)))
}

async fn rooms_create(State(state): State<AppState>, headers: HeaderMap, body: Bytes) -> ApiResult {
    let id = account_id(&state, &headers).await?;
    if !state.config.allow_room_creation && !caller_is_staff(&state, &headers) {
        return json_status(
            StatusCode::FORBIDDEN,
            json!({ "error": "Room creation is disabled on this server." }),
        );
    }
    let fields = parse_body(&headers, &body)?;
    let name = form_first(&fields, "name")
        .or_else(|| form_first(&fields, "Name"))
        .unwrap_or_default()
        .trim()
        .to_string();
    if name.is_empty() {
        return bad_request("A room name is required.");
    }
    if let Some(reason) = room_name_rejection(&name) {
        return bad_request(reason);
    }
    let version: i64 = form_first(&fields, "ugcVersion")
        .and_then(|v| v.parse().ok())
        .unwrap_or(1);
    if version != 1 && version != 2 {
        return bad_request("Unsupported UGC version.");
    }
    let now = now_iso();
    let conn = state.db.lock().await;
    let room_id = next_room_id(&conn)?;
    let all = load_all_rooms(&conn)?;
    if find_room_by_name(&all, &name).is_some() {
        return json_status(
            StatusCode::CONFLICT,
            json!({ "error": "A room with that name already exists." }),
        );
    }
    let sub_id = next_subroom_id(&conn, &all);
    let room = json!({
        "RoomId": room_id, "Name": name, "Description": "", "ImageName": "RoomCard",
        "CreatorAccountId": id, "Accessibility": 0, "PublishState": 0, "IsDorm": false,
        "IsRRO": false, "CloningAllowed": true, "UgcVersion": version, "CreatedAt": now, "PublishedAt": now,
        "MaxPlayers": 16, "SubRooms": [normalize_subroom(&json!({
            "SubRoomId": sub_id, "Name": "Home", "UnitySceneId": DEFAULT_SUBROOM_SCENE,
            "MaxPlayers": 16, "Accessibility": 1, "CreatorAccountId": id
        }), room_id, 16)],
        "Tags": [], "Roles": [], "Stats": { "CheerCount": 0, "FavoriteCount": 0, "VisitorCount": 0, "VisitCount": 0 }
    });
    save_room(&conn, &room)?;
    json_status(StatusCode::OK, serve_room(room))
}

async fn dormroom_get(State(state): State<AppState>, headers: HeaderMap) -> ApiResult {
    let id = account_id(&state, &headers).await?;
    let username = load_account(&state, id)
        .await
        .ok()
        .flatten()
        .map(|a| a.username)
        .unwrap_or_else(|| format!("Player{id}"));
    let conn = state.db.lock().await;
    let mut rooms = load_all_rooms(&conn)?;
    let picked: Option<i64> = conn
        .query_row(
            "SELECT value FROM player_settings WHERE account_id = ?1 AND key = ?2",
            params![id, DORM_ROOM_SETTING_KEY],
            |row| row.get::<_, String>(0),
        )
        .optional()?
        .and_then(|v| v.trim().parse::<i64>().ok());
    if let Some(pid) = picked {
        if let Some(room) = rooms.iter().find(|r| room_id_of(r) == pid) {
            if room_is_dorm(room) && can_manage(room, id) {
                return json_status(StatusCode::OK, json!(pid));
            }
        }
    }
    if let Some(room) = rooms.iter().find(|r| room_is_dorm(r) && can_manage(r, id)) {
        return json_status(StatusCode::OK, json!(room_id_of(room)));
    }
    let room_id = next_room_id(&conn)?;
    let sub_id = next_subroom_id(&conn, &rooms);
    let now = now_iso();
    let room = json!({
        "RoomId": room_id, "Name": format!("@{username}'s Dorm"), "Description": "Your personal dorm room.",
        "ImageName": "DormRoom", "CreatorAccountId": id, "Accessibility": 0, "PublishState": 2,
        "IsDorm": true, "IsRRO": false, "CreatedAt": now, "PublishedAt": now, "MaxPlayers": 8,
        "SubRooms": [normalize_subroom(&json!({
            "SubRoomId": sub_id, "Name": "Home", "UnitySceneId": DEFAULT_SUBROOM_SCENE,
            "MaxPlayers": 8, "Accessibility": 1, "CreatorAccountId": id
        }), room_id, 8)],
        "Tags": [], "Roles": [{ "AccountId": id, "Role": ROLE_CREATOR, "LastChangedByAccountId": Value::Null, "InvitedRole": ROLE_NONE }],
        "Stats": { "CheerCount": 0, "FavoriteCount": 0, "VisitorCount": 0, "VisitCount": 0 }
    });
    save_room(&conn, &room)?;
    rooms.push(room);
    conn.execute(
        "INSERT INTO player_settings (account_id, key, value) VALUES (?1, ?2, ?3)
         ON CONFLICT(account_id, key) DO UPDATE SET value = excluded.value",
        params![id, DORM_ROOM_SETTING_KEY, room_id.to_string()],
    )?;
    json_status(StatusCode::OK, json!(room_id))
}

async fn dormroom_put(
    State(state): State<AppState>,
    headers: HeaderMap,
    uri: Uri,
    body: Bytes,
) -> ApiResult {
    let id = account_id(&state, &headers).await?;
    let fields = parse_body(&headers, &body)?;
    let raw = form_first(&fields, "roomId")
        .or_else(|| form_first(&fields, "room_id"))
        .or_else(|| query_get(uri.query(), "roomId"));
    let refuse = |status: StatusCode, error: &str| -> ApiResult {
        json_status(
            status,
            json!({ "Value": Value::Null, "Success": false, "Error": error, "error_id": Value::Null }),
        )
    };
    let Some(room_id) = raw.as_deref().and_then(|v| v.trim().parse::<i64>().ok()) else {
        return refuse(StatusCode::BAD_REQUEST, "A numeric roomId is required");
    };
    let conn = state.db.lock().await;
    let Some(room) = load_room(&conn, room_id)? else {
        return refuse(StatusCode::NOT_FOUND, "This room does not exist!");
    };
    if !room_is_dorm(&room) || !can_manage(&room, id) {
        return refuse(StatusCode::FORBIDDEN, "That is not one of your dorms!");
    }
    conn.execute(
        "INSERT INTO player_settings (account_id, key, value) VALUES (?1, ?2, ?3)
         ON CONFLICT(account_id, key) DO UPDATE SET value = excluded.value",
        params![id, DORM_ROOM_SETTING_KEY, room_id.to_string()],
    )?;
    json_status(
        StatusCode::OK,
        json!({ "Value": room_id, "Success": true, "Error": Value::Null, "error_id": Value::Null }),
    )
}

async fn showcase_get(State(state): State<AppState>, Path(player_id): Path<String>) -> ApiResult {
    let Ok(player_id) = player_id.trim().parse::<i64>() else {
        return Err(ApiError::not_found("not_found"));
    };
    let conn = state.db.lock().await;
    let raw: Option<String> = conn
        .query_row(
            "SELECT value FROM kv_store WHERE ns = 'showcase' AND key = ?1",
            params![player_id.to_string()],
            |row| row.get(0),
        )
        .optional()?;
    let ids: Vec<i64> = raw
        .and_then(|s| serde_json::from_str::<Vec<Value>>(&s).ok())
        .map(|arr| arr.into_iter().filter_map(|v| as_i64(&v)).collect())
        .unwrap_or_default();
    let mut out = Vec::new();
    for id in ids.into_iter().take(5) {
        if let Some(room) = load_room(&conn, id)? {
            if room_accessibility(&room) == 1 && room_creator_of(&room) == player_id {
                out.push(id);
            }
        }
    }
    json_status(StatusCode::OK, json!(out))
}

// ---------------------------------------------------------------------------
// Handlers: favorites, visits, interactions, boosts
// ---------------------------------------------------------------------------

async fn favorited_by_me(State(state): State<AppState>, headers: HeaderMap, uri: Uri) -> ApiResult {
    let id = account_id(&state, &headers).await?;
    let (skip, take) = page_params(&uri);
    let conn = state.db.lock().await;
    let mut stmt = conn.prepare(
        "SELECT room_id FROM room_interactions WHERE account_id = ?1 AND favorite = 1 ORDER BY updated_at DESC",
    )?;
    let ids: Vec<i64> = stmt
        .query_map(params![id], |row| row.get(0))?
        .collect::<Result<_, _>>()?;
    let mut out = Vec::new();
    for room_id in ids.into_iter().skip(skip).take(take) {
        if let Some(room) = load_room(&conn, room_id)? {
            out.push(room);
        }
    }
    json_status(StatusCode::OK, json!(serve_rooms(out)))
}

fn visited_rooms(
    conn: &Connection,
    account_id: i64,
    own: bool,
    skip: usize,
    take: usize,
) -> Result<Vec<Value>, ApiError> {
    let mut stmt = conn.prepare(
        "SELECT room_id FROM room_visits WHERE account_id = ?1 ORDER BY visited_at DESC",
    )?;
    let ids: Vec<i64> = stmt
        .query_map(params![account_id], |row| row.get(0))?
        .collect::<Result<_, _>>()?;
    let mut out = Vec::new();
    for room_id in ids {
        let Some(room) = load_room(conn, room_id)? else {
            continue;
        };
        let visible = if own {
            room_accessibility(&room) == 1
                || room_creator_of(&room) == account_id
                || can_manage(&room, account_id)
        } else {
            is_listable(&room)
        };
        if visible {
            out.push(room);
        }
    }
    Ok(out.into_iter().skip(skip).take(take).collect())
}

async fn visited_by_me(State(state): State<AppState>, headers: HeaderMap, uri: Uri) -> ApiResult {
    let id = account_id(&state, &headers).await?;
    let (skip, take) = page_params(&uri);
    let conn = state.db.lock().await;
    json_status(
        StatusCode::OK,
        json!(serve_rooms(visited_rooms(&conn, id, true, skip, take)?)),
    )
}

async fn visited_by_me_count(State(state): State<AppState>, headers: HeaderMap) -> ApiResult {
    let id = account_id(&state, &headers).await?;
    let conn = state.db.lock().await;
    let all = visited_rooms(&conn, id, true, 0, usize::MAX)?;
    json_status(StatusCode::OK, json!(all.len()))
}

async fn visited_by_player(
    State(state): State<AppState>,
    headers: HeaderMap,
    Path(player_id): Path<String>,
    uri: Uri,
) -> ApiResult {
    let caller = account_id(&state, &headers).await?;
    let Ok(player_id) = player_id.trim().parse::<i64>() else {
        return Err(ApiError::not_found("not_found"));
    };
    let (skip, take) = page_params(&uri);
    let conn = state.db.lock().await;
    let own = player_id == caller;
    json_status(
        StatusCode::OK,
        json!(serve_rooms(visited_rooms(
            &conn, player_id, own, skip, take
        )?)),
    )
}

async fn interaction_get(
    State(state): State<AppState>,
    headers: HeaderMap,
    Path(room_id): Path<i64>,
) -> ApiResult {
    let id = account_id(&state, &headers).await?;
    let conn = state.db.lock().await;
    let row: Option<(i64, i64)> = conn
        .query_row(
            "SELECT favorite, cheer FROM room_interactions WHERE account_id = ?1 AND room_id = ?2",
            params![id, room_id],
            |row| Ok((row.get(0)?, row.get(1)?)),
        )
        .optional()?;
    let (favorite, cheer) = row.unwrap_or((0, 0));
    json_status(
        StatusCode::OK,
        json!({ "Cheered": cheer != 0, "Favorited": favorite != 0, "LastVisitedAt": now_iso() }),
    )
}

async fn interaction_set(
    state: &AppState,
    headers: &HeaderMap,
    room_id: i64,
    what: &str,
    action: &str,
) -> ApiResult {
    let id = account_id(state, headers).await?;
    let conn = state.db.lock().await;
    conn.execute(
        "INSERT OR IGNORE INTO room_interactions (account_id, room_id, favorite, cheer, updated_at) VALUES (?1, ?2, 0, 0, ?3)",
        params![id, room_id, now_secs()],
    )?;
    let column = if what == "favorite" {
        "favorite"
    } else {
        "cheer"
    };
    let sql = match action {
        "toggle" => format!(
            "UPDATE room_interactions SET {column} = 1 - {column}, updated_at = ?3 WHERE account_id = ?1 AND room_id = ?2"
        ),
        "clear" => format!(
            "UPDATE room_interactions SET {column} = 0, updated_at = ?3 WHERE account_id = ?1 AND room_id = ?2"
        ),
        _ => format!(
            "UPDATE room_interactions SET {column} = 1, updated_at = ?3 WHERE account_id = ?1 AND room_id = ?2"
        ),
    };
    conn.execute(&sql, params![id, room_id, now_secs()])?;
    let (favorite, cheer): (i64, i64) = conn.query_row(
        "SELECT favorite, cheer FROM room_interactions WHERE account_id = ?1 AND room_id = ?2",
        params![id, room_id],
        |row| Ok((row.get(0)?, row.get(1)?)),
    )?;
    json_status(
        StatusCode::OK,
        json!({ "Cheered": cheer != 0, "Favorited": favorite != 0, "LastVisitedAt": now_iso() }),
    )
}

async fn interaction_cheer_put(
    State(state): State<AppState>,
    headers: HeaderMap,
    Path(room_id): Path<i64>,
) -> ApiResult {
    interaction_set(&state, &headers, room_id, "cheer", "toggle").await
}
async fn interaction_cheer_delete(
    State(state): State<AppState>,
    headers: HeaderMap,
    Path(room_id): Path<i64>,
) -> ApiResult {
    interaction_set(&state, &headers, room_id, "cheer", "clear").await
}
async fn interaction_favorite_put(
    State(state): State<AppState>,
    headers: HeaderMap,
    Path(room_id): Path<i64>,
) -> ApiResult {
    interaction_set(&state, &headers, room_id, "favorite", "toggle").await
}
async fn interaction_favorite_delete(
    State(state): State<AppState>,
    headers: HeaderMap,
    Path(room_id): Path<i64>,
) -> ApiResult {
    interaction_set(&state, &headers, room_id, "favorite", "clear").await
}

fn boost_counts(conn: &Connection, room_id: i64, ids: &[i64]) -> HashMap<i64, i64> {
    let mut out: HashMap<i64, i64> = ids.iter().map(|id| (*id, 0)).collect();
    if let Ok(mut stmt) = conn.prepare(
        "SELECT account_id, SUM(units) FROM room_boosts WHERE room_id = ?1 AND updated_at >= ?2 GROUP BY account_id",
    ) {
        let cutoff = now_secs() - 30 * 24 * 3600;
        if let Ok(rows) = stmt.query_map(params![room_id, cutoff], |row| Ok((row.get::<_, i64>(0)?, row.get::<_, i64>(1)?))) {
            for (id, units) in rows.flatten() {
                if ids.is_empty() || out.contains_key(&id) {
                    out.insert(id, units);
                }
            }
        }
    }
    out
}

async fn boost_room_count(State(state): State<AppState>, Path(room_id): Path<i64>) -> ApiResult {
    let conn = state.db.lock().await;
    let _ = ensure_rooms_schema(&conn);
    let total = boost_counts(&conn, room_id, &[]).values().sum::<i64>();
    json_status(StatusCode::OK, json!(total))
}

async fn boost_player_count(
    State(state): State<AppState>,
    Path((room_id, player_id)): Path<(i64, i64)>,
) -> ApiResult {
    let conn = state.db.lock().await;
    let _ = ensure_rooms_schema(&conn);
    let value = boost_counts(&conn, room_id, &[player_id])
        .get(&player_id)
        .copied()
        .unwrap_or(0);
    json_status(StatusCode::OK, json!(value))
}

async fn boost_counts_post(
    State(state): State<AppState>,
    Path(room_id): Path<i64>,
    headers: HeaderMap,
    uri: Uri,
    body: Bytes,
) -> ApiResult {
    let fields = parse_body(&headers, &body).unwrap_or_default();
    let mut ids: Vec<i64> = Vec::new();
    for raw in form_all(&fields, "id").into_iter().chain(
        query_pairs(uri.query())
            .into_iter()
            .filter(|(k, _)| k.eq_ignore_ascii_case("id"))
            .map(|(_, v)| v),
    ) {
        if let Ok(n) = raw.trim().parse::<i64>() {
            if n > 0 && !ids.contains(&n) && ids.len() < MAX_BOOST_COUNT_IDS {
                ids.push(n);
            }
        }
    }
    let conn = state.db.lock().await;
    let _ = ensure_rooms_schema(&conn);
    let counts = boost_counts(&conn, room_id, &ids);
    let mut obj = Map::new();
    for id in ids {
        obj.insert(id.to_string(), json!(counts.get(&id).copied().unwrap_or(0)));
    }
    json_status(StatusCode::OK, Value::Object(obj))
}

// ---------------------------------------------------------------------------
// Handlers: cloning and room settings
// ---------------------------------------------------------------------------

async fn room_clone(
    State(state): State<AppState>,
    headers: HeaderMap,
    Path(room_id): Path<i64>,
    uri: Uri,
    body: Bytes,
) -> ApiResult {
    let caller = match account_id(&state, &headers).await {
        Ok(id) => id,
        Err(_) => {
            return json_status(
                StatusCode::UNAUTHORIZED,
                json!({ "success": false, "error": "Unauthorized", "value": Value::Null }),
            );
        }
    };
    if !state.config.allow_room_creation && !caller_is_staff(&state, &headers) {
        return json_status(
            StatusCode::OK,
            json!(room_envelope(
                None,
                "Room creation is disabled on this server."
            )),
        );
    }
    let fields = parse_body(&headers, &body).unwrap_or_default();
    let name = form_first(&fields, "name")
        .or_else(|| query_get(uri.query(), "name"))
        .unwrap_or_default()
        .trim()
        .to_string();
    if name.is_empty() {
        return json_status(
            StatusCode::OK,
            json!(room_envelope(None, "You must enter a name for your room.")),
        );
    }
    if let Some(reason) = room_name_rejection(&name) {
        return json_status(StatusCode::OK, json!(room_envelope(None, &reason)));
    }
    let conn = state.db.lock().await;
    let rooms = load_all_rooms(&conn)?;
    if find_room_by_name(&rooms, &name).is_some() {
        return json_status(
            StatusCode::OK,
            json!(room_envelope(None, "A room with that name already exists!")),
        );
    }
    let Some(source) = rooms.iter().find(|r| room_id_of(r) == room_id) else {
        return json_status(
            StatusCode::OK,
            json!(room_envelope(None, "You can't clone this room!")),
        );
    };
    if !room_bool(source, "CloningAllowed", "cloningAllowed", true) {
        return json_status(
            StatusCode::OK,
            json!(room_envelope(None, "You can't clone this room!")),
        );
    }
    let new_id = next_room_id(&conn)?;
    let mut next_sub = next_subroom_id(&conn, &rooms);
    let now = now_iso();
    let mut clone = source.clone();
    let obj = clone.as_object_mut().expect("room object");
    obj.insert("RoomId".into(), json!(new_id));
    obj.insert("Name".into(), json!(name));
    obj.insert("CreatorAccountId".into(), json!(caller));
    obj.insert("Accessibility".into(), json!(0));
    obj.insert("PublishState".into(), json!(0));
    obj.insert("IsDorm".into(), json!(false));
    obj.insert("IsRRO".into(), json!(false));
    obj.insert("IsDeveloperOwned".into(), json!(false));
    obj.insert("CloningAllowed".into(), json!(false));
    obj.insert("CreatedAt".into(), json!(now));
    obj.insert("PublishedAt".into(), json!(now));
    obj.insert("Roles".into(), json!([]));
    obj.insert(
        "Stats".into(),
        json!({ "CheerCount": 0, "FavoriteCount": 0, "VisitorCount": 0, "VisitCount": 0 }),
    );
    let kept_tags: Vec<Value> = obj
        .get("Tags")
        .and_then(Value::as_array)
        .map(|a| {
            a.iter()
                .filter(|t| t.get("Type").and_then(as_i64) == Some(1))
                .cloned()
                .collect()
        })
        .unwrap_or_default();
    obj.insert("Tags".into(), Value::Array(kept_tags));
    let mut new_subs = Vec::new();
    if let Some(subs) = obj.get("SubRooms").and_then(Value::as_array).cloned() {
        for mut sub in subs {
            if let Some(sm) = sub.as_object_mut() {
                sm.insert("SubRoomId".into(), json!(next_sub));
                sm.insert("RoomId".into(), json!(new_id));
                if let Some(save) = sm.get_mut("CurrentSave").and_then(Value::as_object_mut) {
                    save.insert("SubRoomId".into(), json!(next_sub));
                    if let Some(save_id) = save.get("SubRoomDataSaveId").and_then(as_i64) {
                        save.insert("SubRoomId".into(), json!(next_sub));
                        let _ = save_id;
                    }
                }
            }
            new_subs.push(sub);
            next_sub += 1;
        }
    }
    if new_subs.is_empty() {
        new_subs.push(default_subroom(new_id, 16));
    }
    obj.insert("SubRooms".into(), Value::Array(new_subs));
    let saved = Value::Object(obj.clone());
    save_room(&conn, &saved)?;
    json_status(StatusCode::OK, json!(room_envelope(Some(saved), "")))
}

/// Shared implementation for manager-only room field updates.
async fn update_room_field(
    state: &AppState,
    headers: &HeaderMap,
    room_id: i64,
    field: &str,
    value: Value,
    require_staff_if_not_owner: bool,
) -> Result<Option<Value>, ApiError> {
    let caller = account_id(state, headers).await?;
    let conn = state.db.lock().await;
    let Some(mut room) = load_room(&conn, room_id)? else {
        return Ok(None);
    };
    let is_manager = can_manage(&room, caller);
    if !is_manager && !(require_staff_if_not_owner && caller_is_staff(state, headers)) {
        return Err(ApiError::forbidden("You are not the owner of this room!"));
    }
    if let Some(obj) = room.as_object_mut() {
        obj.insert(field.to_string(), value);
    }
    save_room(&conn, &room)?;
    Ok(Some(room))
}

async fn room_description_put(
    State(state): State<AppState>,
    headers: HeaderMap,
    Path(room_id): Path<i64>,
    body: Bytes,
) -> ApiResult {
    let caller = account_id(&state, &headers).await?;
    let fields = parse_body(&headers, &body).unwrap_or_default();
    let description = form_first(&fields, "description").unwrap_or_default();
    let conn = state.db.lock().await;
    let Some(mut room) = load_room(&conn, room_id)? else {
        return json_status(
            StatusCode::OK,
            json!(room_result(
                false,
                Some("Rooms.DoesntExist"),
                Some("This room does not exist!")
            )),
        );
    };
    if !can_manage(&room, caller) {
        return json_status(
            StatusCode::OK,
            json!(room_result(
                false,
                Some("Rooms.NotOwner"),
                Some("You are not the owner of this room!")
            )),
        );
    }
    if let Some(obj) = room.as_object_mut() {
        obj.insert("Description".into(), json!(description));
    }
    save_room(&conn, &room)?;
    json_status(StatusCode::OK, json!(room_result(true, None, None)))
}

async fn room_name_put(
    State(state): State<AppState>,
    headers: HeaderMap,
    Path(room_id): Path<i64>,
    body: Bytes,
) -> ApiResult {
    let caller = account_id(&state, &headers).await?;
    let fields = parse_body(&headers, &body).unwrap_or_default();
    let name = form_first(&fields, "name")
        .unwrap_or_default()
        .trim()
        .to_string();
    let conn = state.db.lock().await;
    let Some(mut room) = load_room(&conn, room_id)? else {
        return json_status(
            StatusCode::OK,
            json!(room_result(
                false,
                Some("Rooms.DoesntExist"),
                Some("This room does not exist!")
            )),
        );
    };
    if !can_manage(&room, caller) && !caller_is_staff(&state, &headers) {
        return json_status(
            StatusCode::OK,
            json!(room_result(
                false,
                Some("Rooms.NotOwner"),
                Some("You are not the owner of this room!")
            )),
        );
    }
    if name.is_empty() {
        return json_status(
            StatusCode::OK,
            json!(room_result(
                false,
                Some("Rooms.InvalidName"),
                Some("You must enter a name for your room!")
            )),
        );
    }
    if let Some(reason) = room_name_rejection(&name) {
        return json_status(
            StatusCode::OK,
            json!(room_result(false, Some("Rooms.InvalidName"), Some(&reason))),
        );
    }
    let rooms = load_all_rooms(&conn)?;
    if let Some(existing) = find_room_by_name(&rooms, &name) {
        if room_id_of(&existing) != room_id {
            return json_status(
                StatusCode::OK,
                json!(room_result(
                    false,
                    Some("Rooms.AlreadyExists"),
                    Some("A room with that name already exists!")
                )),
            );
        }
    }
    if let Some(obj) = room.as_object_mut() {
        obj.insert("Name".into(), json!(name));
    }
    save_room(&conn, &room)?;
    json_status(StatusCode::OK, json!(room_result(true, None, None)))
}

async fn room_image_put(
    State(state): State<AppState>,
    headers: HeaderMap,
    Path(room_id): Path<i64>,
    body: Bytes,
) -> ApiResult {
    let caller = account_id(&state, &headers).await?;
    let fields = parse_body(&headers, &body).unwrap_or_default();
    let image_name = form_first(&fields, "imageName")
        .unwrap_or_default()
        .trim()
        .to_string();
    let conn = state.db.lock().await;
    let Some(mut room) = load_room(&conn, room_id)? else {
        return json_status(
            StatusCode::OK,
            json!(room_result(
                false,
                Some("Rooms.DoesntExist"),
                Some("This room does not exist!")
            )),
        );
    };
    let is_owner = room_creator_of(&room) == caller;
    if !is_owner && !caller_is_staff(&state, &headers) {
        return json_status(
            StatusCode::OK,
            json!(room_result(
                false,
                Some("Rooms.NotOwner"),
                Some("You are not the owner of this room!")
            )),
        );
    }
    if image_name.is_empty() {
        return json_status(
            StatusCode::OK,
            json!(room_result(
                false,
                Some("Rooms.InvalidImage"),
                Some("You must provide an image!")
            )),
        );
    }
    if let Some(obj) = room.as_object_mut() {
        obj.insert("ImageName".into(), json!(image_name));
    }
    save_room(&conn, &room)?;
    json_status(StatusCode::OK, json!(room_result(true, None, None)))
}

async fn room_tags_put(
    State(state): State<AppState>,
    headers: HeaderMap,
    Path(room_id): Path<i64>,
    body: Bytes,
) -> ApiResult {
    let caller = account_id(&state, &headers).await?;
    let fields = parse_body(&headers, &body).unwrap_or_default();
    let tags_in: Vec<String> = form_all(&fields, "tag")
        .into_iter()
        .map(|v| v.trim().to_ascii_lowercase())
        .filter(|v| !v.is_empty())
        .collect();
    let auto_tags: Vec<String> = form_all(&fields, "autoTag")
        .into_iter()
        .map(|v| v.trim().to_ascii_lowercase())
        .filter(|v| !v.is_empty())
        .collect();
    let primary = form_first(&fields, "primaryGenreTag")
        .map(|v| v.trim().to_ascii_lowercase())
        .filter(|v| !v.is_empty());
    let conn = state.db.lock().await;
    let Some(room) = load_room(&conn, room_id)? else {
        return json_status(
            StatusCode::OK,
            json!(room_envelope(None, "This room does not exist!")),
        );
    };
    if !can_manage(&room, caller) {
        return json_status(StatusCode::FORBIDDEN, json!({ "error": "Forbidden" }));
    }
    if tags_in.is_empty() && auto_tags.is_empty() && primary.is_none() {
        return json_status(
            StatusCode::OK,
            json!(room_envelope(None, "You must provide a tag!")),
        );
    }
    let existing: Vec<Value> = room
        .get("Tags")
        .and_then(Value::as_array)
        .cloned()
        .unwrap_or_default();
    let mut result: Vec<Value> = Vec::new();
    if tags_in.len() == 1 && auto_tags.is_empty() && primary.is_none() {
        // 2023 toggle form.
        let tag = &tags_in[0];
        let main_tags = ["pvp", "quest", "game", "hangout", "art"];
        if main_tags.contains(&tag.as_str()) {
            result.retain(|t| {
                let name = t
                    .get("Tag")
                    .and_then(Value::as_str)
                    .unwrap_or("")
                    .to_ascii_lowercase();
                !main_tags.contains(&name.as_str()) || name == *tag
            });
        }
        let already = result.iter().any(|t| {
            t.get("Tag")
                .and_then(Value::as_str)
                .map(|s| s.eq_ignore_ascii_case(tag))
                .unwrap_or(false)
                && t.get("Type").and_then(as_i64).unwrap_or(0) == 0
        });
        if already {
            result.retain(|t| {
                !(t.get("Tag")
                    .and_then(Value::as_str)
                    .map(|s| s.eq_ignore_ascii_case(tag))
                    .unwrap_or(false)
                    && t.get("Type").and_then(as_i64).unwrap_or(0) == 0)
            });
        } else {
            result.push(json!({ "Tag": tag, "Type": 0, "IsPrimaryGenre": false }));
        }
    } else {
        // Whole-state save: replace user tags, keep derived tags, add auto tags.
        result = existing
            .into_iter()
            .filter(|t| t.get("Type").and_then(as_i64).unwrap_or(0) != 0)
            .collect();
        for tag in &tags_in {
            result.retain(|t| {
                !t.get("Tag")
                    .and_then(Value::as_str)
                    .map(|s| s.eq_ignore_ascii_case(tag))
                    .unwrap_or(false)
            });
            result.push(json!({ "Tag": tag, "Type": 0, "IsPrimaryGenre": false }));
        }
        for tag in &auto_tags {
            result.retain(|t| {
                !t.get("Tag")
                    .and_then(Value::as_str)
                    .map(|s| s.eq_ignore_ascii_case(tag))
                    .unwrap_or(false)
            });
            result.push(json!({ "Tag": tag, "Type": 1, "IsPrimaryGenre": false }));
        }
        if let Some(genre) = &primary {
            let mut found = false;
            for t in result.iter_mut() {
                let is_genre = t
                    .get("Tag")
                    .and_then(Value::as_str)
                    .map(|s| s.eq_ignore_ascii_case(genre))
                    .unwrap_or(false);
                if let Some(obj) = t.as_object_mut() {
                    obj.insert("IsPrimaryGenre".into(), json!(is_genre));
                }
                if is_genre {
                    found = true;
                }
            }
            if !found {
                result.push(json!({ "Tag": genre, "Type": 0, "IsPrimaryGenre": true }));
            }
        }
    }
    let mut updated = room;
    if let Some(obj) = updated.as_object_mut() {
        obj.insert("Tags".into(), Value::Array(result));
    }
    save_room(&conn, &updated)?;
    json_status(StatusCode::OK, json!(room_envelope(Some(updated), "")))
}

async fn room_delete(
    State(state): State<AppState>,
    headers: HeaderMap,
    Path(room_id): Path<i64>,
) -> ApiResult {
    let caller = account_id(&state, &headers).await?;
    let conn = state.db.lock().await;
    let Some(room) = load_room(&conn, room_id)? else {
        return json_status(
            StatusCode::OK,
            json!(room_result(
                false,
                Some("Rooms.DoesntExist"),
                Some("This room does not exist!")
            )),
        );
    };
    if room_creator_of(&room) != caller && !caller_is_developer(&state, &headers) {
        return json_status(
            StatusCode::OK,
            json!(room_result(
                false,
                Some("Rooms.NotOwner"),
                Some("You are not the owner of this room!")
            )),
        );
    }
    conn.execute("DELETE FROM rooms WHERE room_id = ?1", params![room_id])?;
    conn.execute("DELETE FROM subrooms WHERE room_id = ?1", params![room_id])?;
    conn.execute(
        "DELETE FROM room_interactions WHERE room_id = ?1",
        params![room_id],
    )?;
    conn.execute(
        "DELETE FROM room_visits WHERE room_id = ?1",
        params![room_id],
    )?;
    json_status(StatusCode::OK, json!(room_result(true, None, None)))
}

async fn room_field_put(
    state: &AppState,
    headers: &HeaderMap,
    room_id: i64,
    body: &Bytes,
    field: &str,
    value_key: &str,
    numeric: bool,
) -> ApiResult {
    let caller = account_id(state, headers).await?;
    let fields = parse_body(headers, body).unwrap_or_default();
    let raw = form_first(&fields, value_key);
    let value = if numeric {
        match raw.as_deref().and_then(|v| v.trim().parse::<i64>().ok()) {
            Some(v) => json!(v),
            None => {
                return json_status(
                    StatusCode::OK,
                    json!(room_envelope(None, "You must provide a valid value!")),
                );
            }
        }
    } else {
        let Some(raw) = raw else {
            return json_status(
                StatusCode::OK,
                json!(room_envelope(None, "You must provide a valid value!")),
            );
        };
        json!(raw.trim().to_ascii_lowercase() == "true" || raw.trim() == "1")
    };
    let conn = state.db.lock().await;
    let Some(mut room) = load_room(&conn, room_id)? else {
        return json_status(
            StatusCode::OK,
            json!(room_envelope(None, "This room does not exist!")),
        );
    };
    if !can_manage(&room, caller) && !caller_is_staff(state, headers) {
        return json_status(StatusCode::FORBIDDEN, json!({ "error": "Forbidden" }));
    }
    if let Some(obj) = room.as_object_mut() {
        obj.insert(field.to_string(), value);
    }
    save_room(&conn, &room)?;
    json_status(StatusCode::OK, json!(room_envelope(Some(room), "")))
}

macro_rules! field_put_handler {
    ($name:ident, $field:literal, $key:literal, $num:expr) => {
        async fn $name(
            State(state): State<AppState>,
            headers: HeaderMap,
            Path(room_id): Path<i64>,
            body: Bytes,
        ) -> ApiResult {
            room_field_put(&state, &headers, room_id, &body, $field, $key, $num).await
        }
    };
}

field_put_handler!(
    room_accessibility_put,
    "Accessibility",
    "accessibility",
    true
);
field_put_handler!(room_cloning_put, "CloningAllowed", "cloningAllowed", false);
field_put_handler!(
    room_max_players_mode_put,
    "MaxPlayerCalculationMode",
    "maxPlayerCalculationMode",
    true
);
field_put_handler!(room_warning_put, "WarningMask", "warningMask", true);
field_put_handler!(
    room_loadscreen_put,
    "LoadScreenLocked",
    "loadScreenLocked",
    false
);
field_put_handler!(
    room_exclude_put,
    "ExcludeFromLists",
    "excludeFromLists",
    false
);

async fn room_anticheat_put(
    State(state): State<AppState>,
    headers: HeaderMap,
    Path(room_id): Path<i64>,
    body: Bytes,
) -> ApiResult {
    let caller = account_id(&state, &headers).await?;
    if !state.config.allow_room_creation && !caller_is_staff(&state, &headers) {
        return json_status(
            StatusCode::FORBIDDEN,
            json!({ "error": "Room creation is disabled on this server." }),
        );
    }
    let fields = parse_body(&headers, &body).unwrap_or_default();
    let conn = state.db.lock().await;
    let Some(mut room) = load_room(&conn, room_id)? else {
        return json_status(
            StatusCode::OK,
            json!(room_envelope(None, "This room does not exist!")),
        );
    };
    if !can_manage(&room, caller) && !caller_is_staff(&state, &headers) {
        return json_status(StatusCode::FORBIDDEN, json!({ "error": "Forbidden" }));
    }
    if let Some(obj) = room.as_object_mut() {
        for (k, v) in &fields {
            if k.eq_ignore_ascii_case("toxmodEnabled") {
                obj.insert(
                    "ToxmodEnabled".into(),
                    json!(v.eq_ignore_ascii_case("true")),
                );
            }
        }
    }
    save_room(&conn, &room)?;
    json_status(StatusCode::OK, json!(room_envelope(Some(room), "")))
}

// ---------------------------------------------------------------------------
// Handlers: roles, bans, leaderboards
// ---------------------------------------------------------------------------

async fn room_roles_get(
    State(state): State<AppState>,
    headers: HeaderMap,
    Path(room_id): Path<i64>,
) -> ApiResult {
    let caller = account_id(&state, &headers).await?;
    let conn = state.db.lock().await;
    let Some(room) = load_room(&conn, room_id)? else {
        return json_status(
            StatusCode::OK,
            json!(result_envelope(false, Some("This room does not exist!"))),
        );
    };
    if !can_manage(&room, caller) && !caller_is_staff(&state, &headers) {
        return json_status(StatusCode::FORBIDDEN, json!({ "error": "Forbidden" }));
    }
    json_status(
        StatusCode::OK,
        json!({
            "Value": { "RoomId": room_id, "Roles": room.get("Roles").cloned().unwrap_or_else(|| json!([])) },
            "Success": true, "Error": Value::Null, "error_id": Value::Null
        }),
    )
}

async fn room_role_put(
    State(state): State<AppState>,
    headers: HeaderMap,
    Path((room_id, target_account_id)): Path<(i64, i64)>,
    uri: Uri,
    body: Bytes,
) -> ApiResult {
    let caller = account_id(&state, &headers).await?;
    let fields = parse_body(&headers, &body).unwrap_or_default();
    let role: i64 = form_first(&fields, "role")
        .or_else(|| query_get(uri.query(), "role"))
        .and_then(|v| v.parse().ok())
        .unwrap_or(-1);
    if role < 0 {
        return json_status(
            StatusCode::OK,
            json!(result_envelope(false, Some("A role is required."))),
        );
    }
    let conn = state.db.lock().await;
    let Some(mut room) = load_room(&conn, room_id)? else {
        return json_status(
            StatusCode::OK,
            json!(result_envelope(false, Some("This room does not exist!"))),
        );
    };
    if !can_manage(&room, caller) && !caller_is_staff(&state, &headers) {
        return json_status(StatusCode::FORBIDDEN, json!({ "error": "Forbidden" }));
    }
    let mut roles = room
        .get("Roles")
        .and_then(Value::as_array)
        .cloned()
        .unwrap_or_default();
    roles.retain(|r| r.get("AccountId").and_then(as_i64) != Some(target_account_id));
    if role != ROLE_NONE {
        roles.push(
            json!({ "AccountId": target_account_id, "Role": role, "InvitedRole": Value::Null }),
        );
    }
    if let Some(obj) = room.as_object_mut() {
        obj.insert("Roles".into(), Value::Array(roles));
    }
    save_room(&conn, &room)?;
    json_status(
        StatusCode::OK,
        json!({ "Value": serve_room(room), "Success": true, "Error": Value::Null, "error_id": Value::Null }),
    )
}

async fn room_role_invite(
    State(state): State<AppState>,
    headers: HeaderMap,
    Path((room_id, target_account_id)): Path<(i64, i64)>,
    uri: Uri,
    body: Bytes,
) -> ApiResult {
    let caller = account_id(&state, &headers).await?;
    let fields = parse_body(&headers, &body).unwrap_or_default();
    let role: i64 = form_first(&fields, "role")
        .or_else(|| query_get(uri.query(), "role"))
        .and_then(|v| v.parse().ok())
        .unwrap_or(ROLE_COOWNER);
    let conn = state.db.lock().await;
    let Some(mut room) = load_room(&conn, room_id)? else {
        return json_status(
            StatusCode::OK,
            json!(result_envelope(false, Some("This room does not exist!"))),
        );
    };
    if !can_manage(&room, caller) {
        return json_status(StatusCode::FORBIDDEN, json!({ "error": "Forbidden" }));
    }
    let mut roles = room
        .get("Roles")
        .and_then(Value::as_array)
        .cloned()
        .unwrap_or_default();
    roles.retain(|r| r.get("AccountId").and_then(as_i64) != Some(target_account_id));
    roles.push(json!({ "AccountId": target_account_id, "Role": 0, "InvitedRole": role }));
    if let Some(obj) = room.as_object_mut() {
        obj.insert("Roles".into(), Value::Array(roles));
    }
    save_room(&conn, &room)?;
    conn.execute(
        "INSERT OR IGNORE INTO kv_store (ns, key, value) VALUES ('room_invites', ?1, ?2)",
        params![
            format!("{target_account_id}:{room_id}"),
            json!({ "Role": role, "RoomId": room_id }).to_string()
        ],
    )?;
    json_status(StatusCode::OK, json!(result_envelope(true, None)))
}

async fn room_bans_get(
    State(state): State<AppState>,
    headers: HeaderMap,
    Path(room_id): Path<i64>,
) -> ApiResult {
    let caller = account_id(&state, &headers).await?;
    let conn = state.db.lock().await;
    let Some(room) = load_room(&conn, room_id)? else {
        return json_status(StatusCode::OK, json!([]));
    };
    if !can_manage(&room, caller) && !caller_is_staff(&state, &headers) {
        return Err(ApiError::forbidden("Forbidden"));
    }
    let mut stmt =
        conn.prepare("SELECT data FROM room_bans WHERE room_id = ?1 ORDER BY rowid DESC")?;
    let bans: Vec<Value> = stmt
        .query_map(params![room_id], |row| row.get::<_, String>(0))?
        .flatten()
        .filter_map(|s| serde_json::from_str(&s).ok())
        .collect();
    json_status(StatusCode::OK, json!(bans))
}

async fn room_bans_history(
    State(state): State<AppState>,
    headers: HeaderMap,
    Path(room_id): Path<i64>,
) -> ApiResult {
    room_bans_get(State(state), headers, Path(room_id)).await
}

async fn room_ban_post(
    State(state): State<AppState>,
    headers: HeaderMap,
    Path(room_id): Path<i64>,
    body: Bytes,
) -> ApiResult {
    let caller = account_id(&state, &headers).await?;
    let fields = parse_body(&headers, &body).unwrap_or_default();
    let banned: Option<i64> = form_first(&fields, "playerId")
        .or_else(|| form_first(&fields, "accountId"))
        .and_then(|v| v.parse().ok());
    let reason = form_first(&fields, "reason").unwrap_or_default();
    let conn = state.db.lock().await;
    let Some(room) = load_room(&conn, room_id)? else {
        return json_status(
            StatusCode::OK,
            json!({ "success": false, "error": "This room does not exist!", "value": Value::Null }),
        );
    };
    if !can_manage(&room, caller) && !caller_is_staff(&state, &headers) {
        return Err(ApiError::forbidden("Forbidden"));
    }
    let Some(banned) = banned else {
        return json_status(
            StatusCode::OK,
            json!({ "success": false, "error": "A player is required.", "value": Value::Null }),
        );
    };
    let ban = json!({
        "RoomId": room_id, "AccountId": banned, "PlayerId": banned, "BannedAccountId": banned,
        "BannedByAccountId": caller, "Reason": reason, "CreatedAt": now_iso(),
        "ExpiresAt": Value::Null, "IsActive": true,
    });
    conn.execute(
        "INSERT INTO room_bans (room_id, account_id, data) VALUES (?1, ?2, ?3)
         ON CONFLICT(room_id, account_id) DO UPDATE SET data = excluded.data",
        params![room_id, banned, ban.to_string()],
    )?;
    json_status(
        StatusCode::OK,
        json!({ "success": true, "error": "", "value": ban }),
    )
}

async fn room_ban_delete(
    State(state): State<AppState>,
    headers: HeaderMap,
    Path((room_id, player_id)): Path<(i64, i64)>,
) -> ApiResult {
    let caller = account_id(&state, &headers).await?;
    let conn = state.db.lock().await;
    let Some(room) = load_room(&conn, room_id)? else {
        return json_status(
            StatusCode::OK,
            json!({ "success": false, "error": "This room does not exist!", "value": Value::Null }),
        );
    };
    if !can_manage(&room, caller) && !caller_is_staff(&state, &headers) {
        return Err(ApiError::forbidden("Forbidden"));
    }
    conn.execute(
        "DELETE FROM room_bans WHERE room_id = ?1 AND account_id = ?2",
        params![room_id, player_id],
    )?;
    json_status(
        StatusCode::OK,
        json!({ "success": true, "error": "", "value": Value::Null }),
    )
}

async fn room_ban_is_banned(
    State(state): State<AppState>,
    Path((room_id, player_id)): Path<(i64, i64)>,
) -> ApiResult {
    let conn = state.db.lock().await;
    let is_banned = conn
        .query_row(
            "SELECT EXISTS(SELECT 1 FROM room_bans WHERE room_id = ?1 AND account_id = ?2)",
            params![room_id, player_id],
            |row| row.get::<_, i64>(0),
        )
        .unwrap_or(0)
        == 1;
    json_status(StatusCode::OK, json!(is_banned))
}

async fn room_ban_is_banned_enveloped(
    State(state): State<AppState>,
    Path((room_id, player_id)): Path<(i64, i64)>,
) -> ApiResult {
    let conn = state.db.lock().await;
    let is_banned = conn
        .query_row(
            "SELECT EXISTS(SELECT 1 FROM room_bans WHERE room_id = ?1 AND account_id = ?2)",
            params![room_id, player_id],
            |row| row.get::<_, i64>(0),
        )
        .unwrap_or(0)
        == 1;
    json_status(
        StatusCode::OK,
        json!({ "success": true, "error": "", "value": is_banned }),
    )
}

async fn room_bans_bulk_delete(
    State(state): State<AppState>,
    headers: HeaderMap,
    Path(room_id): Path<i64>,
    body: Bytes,
) -> ApiResult {
    let caller = account_id(&state, &headers).await?;
    let fields = parse_body(&headers, &body).unwrap_or_default();
    let conn = state.db.lock().await;
    let Some(room) = load_room(&conn, room_id)? else {
        return json_status(
            StatusCode::OK,
            json!({ "success": true, "error": "", "value": Value::Null }),
        );
    };
    if !can_manage(&room, caller) && !caller_is_staff(&state, &headers) {
        return Err(ApiError::forbidden("Forbidden"));
    }
    for raw in form_all(&fields, "playerId")
        .into_iter()
        .chain(form_all(&fields, "accountId"))
    {
        if let Ok(id) = raw.trim().parse::<i64>() {
            conn.execute(
                "DELETE FROM room_bans WHERE room_id = ?1 AND account_id = ?2",
                params![room_id, id],
            )?;
        }
    }
    json_status(
        StatusCode::OK,
        json!({ "success": true, "error": "", "value": Value::Null }),
    )
}

async fn room_leaderboard_write(
    State(state): State<AppState>,
    headers: HeaderMap,
    Path((room_id, leaderboard_id)): Path<(i64, i64)>,
    method: axum::http::Method,
) -> ApiResult {
    let caller = account_id(&state, &headers).await?;
    let conn = state.db.lock().await;
    let Some(room) = load_room(&conn, room_id)? else {
        return json_status(
            StatusCode::OK,
            json!(result_envelope(false, Some("This room does not exist!"))),
        );
    };
    if !can_manage(&room, caller) && !caller_is_staff(&state, &headers) {
        return Err(ApiError::forbidden("Forbidden"));
    }
    let _ = leaderboard_id;
    let _ = method;
    json_status(StatusCode::OK, json!(result_envelope(true, None)))
}

// ---------------------------------------------------------------------------
// Handlers: subrooms (create, delete, modify, accessibility, permissions, saves)
// ---------------------------------------------------------------------------

fn subroom_index(room: &Value, subroom_id: i64) -> Option<usize> {
    room.get("SubRooms")
        .and_then(Value::as_array)
        .and_then(|arr| {
            arr.iter()
                .position(|s| s.get("SubRoomId").and_then(as_i64) == Some(subroom_id))
        })
}

async fn subroom_create(
    State(state): State<AppState>,
    headers: HeaderMap,
    Path(room_id): Path<i64>,
    body: Bytes,
) -> ApiResult {
    let caller = account_id(&state, &headers).await?;
    let fields = parse_body(&headers, &body).unwrap_or_default();
    let conn = state.db.lock().await;
    let Some(mut room) = load_room(&conn, room_id)? else {
        return json_status(
            StatusCode::OK,
            json!(room_envelope(None, "This room does not exist!")),
        );
    };
    if !can_manage(&room, caller) {
        return json_status(StatusCode::FORBIDDEN, json!({ "error": "Forbidden" }));
    }
    let rooms = load_all_rooms(&conn)?;
    let new_id = next_subroom_id(&conn, &rooms);
    let name = form_first(&fields, "name").unwrap_or_else(|| "SubRoom".to_string());
    let cap: i64 = form_first(&fields, "maxPlayers")
        .and_then(|v| v.parse().ok())
        .unwrap_or(8);
    let new_sub = normalize_subroom(
        &json!({
            "SubRoomId": new_id, "Name": name, "UnitySceneId": DEFAULT_SUBROOM_SCENE,
            "MaxPlayers": cap, "Accessibility": 1, "CreatorAccountId": caller
        }),
        room_id,
        cap,
    );
    let mut subs = room
        .get("SubRooms")
        .and_then(Value::as_array)
        .cloned()
        .unwrap_or_default();
    subs.push(new_sub.clone());
    if let Some(obj) = room.as_object_mut() {
        obj.insert("SubRooms".into(), Value::Array(subs));
    }
    save_room(&conn, &room)?;
    json_status(
        StatusCode::OK,
        json!({ "Value": serve_room(room), "Success": true, "Error": Value::Null, "error_id": Value::Null }),
    )
}

async fn subroom_delete(
    State(state): State<AppState>,
    headers: HeaderMap,
    Path((room_id, subroom_id)): Path<(i64, i64)>,
) -> ApiResult {
    let caller = account_id(&state, &headers).await?;
    let conn = state.db.lock().await;
    let Some(mut room) = load_room(&conn, room_id)? else {
        return json_status(
            StatusCode::OK,
            json!(room_envelope(None, "This room does not exist!")),
        );
    };
    if !can_manage(&room, caller) {
        return json_status(StatusCode::FORBIDDEN, json!({ "error": "Forbidden" }));
    }
    let Some(idx) = subroom_index(&room, subroom_id) else {
        return json_status(
            StatusCode::NOT_FOUND,
            json!({ "error": "Subroom not found" }),
        );
    };
    let mut subs = room
        .get("SubRooms")
        .and_then(Value::as_array)
        .cloned()
        .unwrap_or_default();
    if subs.len() <= 1 {
        return json_status(
            StatusCode::OK,
            json!(room_envelope(
                None,
                "A room must have at least one subroom!"
            )),
        );
    }
    subs.remove(idx);
    if let Some(obj) = room.as_object_mut() {
        obj.insert("SubRooms".into(), Value::Array(subs));
    }
    save_room(&conn, &room)?;
    json_status(
        StatusCode::OK,
        json!({ "Value": serve_room(room), "Success": true, "Error": Value::Null, "error_id": Value::Null }),
    )
}

async fn subroom_modify(
    State(state): State<AppState>,
    headers: HeaderMap,
    Path((room_id, subroom_id)): Path<(i64, i64)>,
    body: Bytes,
) -> ApiResult {
    let caller = account_id(&state, &headers).await?;
    let fields = parse_body(&headers, &body).unwrap_or_default();
    let conn = state.db.lock().await;
    let Some(mut room) = load_room(&conn, room_id)? else {
        return json_status(
            StatusCode::OK,
            json!(room_envelope(None, "This room does not exist!")),
        );
    };
    if !can_manage(&room, caller) {
        return json_status(StatusCode::FORBIDDEN, json!({ "error": "Forbidden" }));
    }
    let Some(idx) = subroom_index(&room, subroom_id) else {
        return json_status(
            StatusCode::NOT_FOUND,
            json!({ "error": "Subroom not found" }),
        );
    };
    let mut subs = room
        .get("SubRooms")
        .and_then(Value::as_array)
        .cloned()
        .unwrap_or_default();
    if let Some(sub) = subs.get_mut(idx).and_then(Value::as_object_mut) {
        for (key, target) in [("name", "Name"), ("description", "Description")] {
            if let Some(v) = form_first(&fields, key) {
                sub.insert(target.into(), json!(v));
            }
        }
        for (key, target) in [
            ("maxPlayers", "MaxPlayers"),
            ("accessibility", "Accessibility"),
        ] {
            if let Some(v) = form_first(&fields, key).and_then(|v| v.trim().parse::<i64>().ok()) {
                sub.insert(target.into(), json!(v));
            }
        }
    }
    if let Some(obj) = room.as_object_mut() {
        obj.insert("SubRooms".into(), Value::Array(subs));
    }
    save_room(&conn, &room)?;
    json_status(
        StatusCode::OK,
        json!({ "Value": serve_room(room), "Success": true, "Error": Value::Null, "error_id": Value::Null }),
    )
}

async fn subroom_accessibility_put(
    State(state): State<AppState>,
    headers: HeaderMap,
    Path((room_id, subroom_id)): Path<(i64, i64)>,
    body: Bytes,
) -> ApiResult {
    let caller = account_id(&state, &headers).await?;
    let fields = parse_body(&headers, &body).unwrap_or_default();
    let raw = form_first(&fields, "accessibility").unwrap_or_default();
    let access = match raw.trim().to_ascii_lowercase().as_str() {
        "private" => Some(0),
        "public" => Some(1),
        "unlisted" => Some(2),
        "devonly" | "dev_only" => Some(3),
        "devunlisted" | "dev_unlisted" => Some(4),
        other => other.parse::<i64>().ok(),
    };
    let Some(access) = access else {
        return json_status(
            StatusCode::OK,
            json!(room_envelope(
                None,
                "You must provide a valid accessibility!"
            )),
        );
    };
    let conn = state.db.lock().await;
    let Some(mut room) = load_room(&conn, room_id)? else {
        return json_status(
            StatusCode::OK,
            json!(room_envelope(None, "This room does not exist!")),
        );
    };
    if !can_manage(&room, caller) && !caller_is_staff(&state, &headers) {
        return json_status(StatusCode::FORBIDDEN, json!({ "error": "Forbidden" }));
    }
    let Some(idx) = subroom_index(&room, subroom_id) else {
        return json_status(
            StatusCode::NOT_FOUND,
            json!({ "error": "Subroom not found" }),
        );
    };
    let mut subs = room
        .get("SubRooms")
        .and_then(Value::as_array)
        .cloned()
        .unwrap_or_default();
    if let Some(sub) = subs.get_mut(idx).and_then(Value::as_object_mut) {
        sub.insert("Accessibility".into(), json!(access));
    }
    if let Some(obj) = room.as_object_mut() {
        obj.insert("SubRooms".into(), Value::Array(subs));
    }
    save_room(&conn, &room)?;
    json_status(
        StatusCode::OK,
        json!({ "Value": serve_room(room), "Success": true, "Error": Value::Null, "error_id": Value::Null }),
    )
}

fn permission_names() -> Vec<&'static str> {
    let mut names: Vec<&'static str> = BUILD_PERMISSIONS.to_vec();
    for name in [
        "CAN_TALK",
        "CAN_SELF_REVIVE",
        "CAN_END_GAMES_EARLY",
        "CAN_MODIFY_ROOM_WIDE_ASSETS",
        "CAN_EDIT_ROOM_ROLES",
        "CAN_SAVE_ROOM",
        "CAN_PUBLISH_ROOM",
        "CAN_RESTORE_ROOM",
        "CAN_EDIT_MAIN_ROOM_SETTINGS",
        "CAN_EDIT_ROOM_ECON_SETTINGS",
        "CAN_CREATE_SUBROOMS",
        "CAN_NAME_SUBROOMS",
        "CAN_EDIT_SUBROOM_SETTINGS",
        "CAN_RESET_CLOUD_VARIABLES",
        "CAN_DELETE_CLOUD_VARIABLES",
        "CAN_EDIT_ROOM_PROGRESSION",
        "CAN_CLONE_ROOM",
        "CAN_CLONE_SUBROOMS",
        "CAN_MOVE_SUBROOMS",
        "CAN_DELETE_SUBROOMS",
        "CAN_EDIT_CIRCUITS",
    ] {
        if !names.contains(&name) {
            names.push(name);
        }
    }
    names
}

fn permission_default(permission: &str, role: i64) -> &'static str {
    let build = BUILD_PERMISSIONS.contains(&permission);
    let contributor = [
        "CAN_EDIT_CIRCUITS",
        "CAN_TALK",
        "CAN_SELF_REVIVE",
        "CAN_END_GAMES_EARLY",
        "CAN_MODIFY_ROOM_WIDE_ASSETS",
    ]
    .contains(&permission);
    let manager = [
        "CAN_EDIT_ROOM_ROLES",
        "CAN_SAVE_ROOM",
        "CAN_PUBLISH_ROOM",
        "CAN_RESTORE_ROOM",
        "CAN_EDIT_MAIN_ROOM_SETTINGS",
        "CAN_EDIT_ROOM_ECON_SETTINGS",
        "CAN_CREATE_SUBROOMS",
        "CAN_NAME_SUBROOMS",
        "CAN_EDIT_SUBROOM_SETTINGS",
        "CAN_RESET_CLOUD_VARIABLES",
        "CAN_DELETE_CLOUD_VARIABLES",
        "CAN_EDIT_ROOM_PROGRESSION",
    ]
    .contains(&permission);
    let creator = [
        "CAN_CLONE_ROOM",
        "CAN_CLONE_SUBROOMS",
        "CAN_MOVE_SUBROOMS",
        "CAN_DELETE_SUBROOMS",
    ]
    .contains(&permission);
    let allowed = if build {
        role >= ROLE_COOWNER
    } else if contributor {
        role >= ROLE_CONTRIBUTOR
    } else if manager {
        role >= ROLE_COOWNER
    } else if creator {
        role == ROLE_CREATOR
    } else {
        false
    };
    if allowed { "True" } else { "False" }
}

fn load_permission_overrides(conn: &Connection, room_id: i64, subroom_id: i64) -> Vec<Value> {
    let existing: Option<String> = conn
        .query_row(
            "SELECT data FROM subroom_permissions WHERE room_id = ?1 AND subroom_id = ?2",
            params![room_id, subroom_id],
            |row| row.get(0),
        )
        .optional()
        .ok()
        .flatten();
    existing
        .and_then(|s| serde_json::from_str::<Vec<Value>>(&s).ok())
        .unwrap_or_default()
}

fn photon_permissions(account_id: i64, role: i64, overrides: &[Value]) -> Vec<Value> {
    let mut names: Vec<String> = BUILD_PERMISSIONS.iter().map(|s| s.to_string()).collect();
    if role >= ROLE_COOWNER {
        for name in permission_names() {
            if !names.iter().any(|n| n == name) {
                names.push(name.to_string());
            }
        }
    }
    for entry in overrides {
        if let Some(name) = entry.get("Permission").and_then(Value::as_str) {
            if !name.is_empty() && !names.iter().any(|n| n == name) {
                names.push(name.to_string());
            }
        }
    }
    let type_of = |name: &str| -> i64 {
        overrides
            .iter()
            .find(|o| o.get("Permission").and_then(Value::as_str) == Some(name))
            .and_then(|o| o.get("Type"))
            .and_then(as_i64)
            .unwrap_or(0)
    };
    let default_value = |name: &str, at: i64| -> String {
        match type_of(name) {
            1 => "0".to_string(),
            2 => "[]".to_string(),
            _ => permission_default(name, at).to_string(),
        }
    };
    let tiers = if role >= ROLE_COOWNER {
        vec![
            ROLE_NONE,
            ROLE_HOST,
            ROLE_MODERATOR,
            ROLE_CONTRIBUTOR,
            ROLE_COOWNER,
            ROLE_CREATOR,
        ]
    } else if role == ROLE_NONE {
        vec![ROLE_NONE]
    } else {
        vec![ROLE_NONE, role]
    };
    let mut rows = Vec::new();
    for tier in tiers {
        for permission in &names {
            let stored = overrides.iter().find(|o| {
                o.get("Permission").and_then(Value::as_str) == Some(permission.as_str())
                    && o.get("Role").and_then(as_i64) == Some(tier)
            });
            let value = stored
                .and_then(|o| o.get("Value").and_then(Value::as_str))
                .map(str::to_string)
                .unwrap_or_else(|| default_value(permission, tier));
            rows.push(json!({
                "Override": true,
                "Permission": permission,
                "Role": tier,
                "Type": type_of(permission),
                "Value": value,
            }));
        }
    }
    let _ = account_id;
    rows
}

async fn subroom_permissions_get(
    State(state): State<AppState>,
    headers: HeaderMap,
    Path((room_id, subroom_id)): Path<(i64, i64)>,
) -> ApiResult {
    let caller = account_id(&state, &headers).await?;
    let conn = state.db.lock().await;
    let Some(room) = load_room(&conn, room_id)? else {
        return json_status(
            StatusCode::OK,
            json!(result_envelope(false, Some("This room does not exist!"))),
        );
    };
    let role = role_in(&room, caller);
    if !can_manage(&room, caller) && role == ROLE_NONE {
        return json_status(StatusCode::FORBIDDEN, json!({ "error": "Forbidden" }));
    }
    let overrides = load_permission_overrides(&conn, room_id, subroom_id);
    json_status(
        StatusCode::OK,
        json!({
            "Value": photon_permissions(caller, role, &overrides),
            "Success": true, "Error": Value::Null, "error_id": Value::Null
        }),
    )
}

async fn subroom_permissions_put(
    State(state): State<AppState>,
    headers: HeaderMap,
    Path((room_id, subroom_id)): Path<(i64, i64)>,
    body: Bytes,
) -> ApiResult {
    let caller = account_id(&state, &headers).await?;
    let fields = parse_body(&headers, &body).unwrap_or_default();
    let conn = state.db.lock().await;
    let _ = ensure_rooms_schema(&conn);
    let Some(room) = load_room(&conn, room_id)? else {
        return json_status(
            StatusCode::OK,
            json!(result_envelope(false, Some("This room does not exist!"))),
        );
    };
    if !can_manage(&room, caller) {
        return json_status(StatusCode::FORBIDDEN, json!({ "error": "Forbidden" }));
    }
    let existing: Option<String> = conn
        .query_row(
            "SELECT data FROM subroom_permissions WHERE room_id = ?1 AND subroom_id = ?2",
            params![room_id, subroom_id],
            |row| row.get(0),
        )
        .optional()?;
    let mut stored: Vec<Value> = existing
        .and_then(|s| serde_json::from_str(&s).ok())
        .unwrap_or_default();
    let entries: Vec<Value> = serde_json::from_slice::<Value>(&body)
        .ok()
        .and_then(|v| v.as_array().cloned())
        .unwrap_or_default();
    if entries.is_empty() && !fields.is_empty() {
        let permission = form_first(&fields, "permission")
            .or_else(|| form_first(&fields, "Permission"))
            .unwrap_or_default();
        let role: i64 = form_first(&fields, "role")
            .and_then(|v| v.parse().ok())
            .unwrap_or(0);
        let value = form_first(&fields, "value").unwrap_or_default();
        let override_flag = form_first(&fields, "override")
            .map(|v| v.eq_ignore_ascii_case("true"))
            .unwrap_or(true);
        if !permission.is_empty() {
            let ty: i64 = form_first(&fields, "type")
                .and_then(|v| v.parse().ok())
                .unwrap_or(0);
            stored.retain(|p| {
                !(p.get("Permission").and_then(Value::as_str) == Some(permission.as_str())
                    && p.get("Role").and_then(as_i64) == Some(role))
            });
            if override_flag && !value.is_empty() {
                stored.push(json!({ "Override": true, "Permission": permission, "Role": role, "Type": ty, "Value": value }));
            }
        }
    }
    for entry in entries {
        let Some(obj) = entry.as_object() else {
            continue;
        };
        let permission = obj
            .get("Permission")
            .and_then(Value::as_str)
            .unwrap_or("")
            .trim()
            .to_string();
        let Some(role) = obj.get("Role").and_then(as_i64) else {
            continue;
        };
        if permission.is_empty() {
            continue;
        }
        let override_flag = obj
            .get("Override")
            .map(|v| as_bool(v).unwrap_or(false))
            .unwrap_or(false);
        stored.retain(|p| {
            !(p.get("Permission").and_then(Value::as_str) == Some(permission.as_str())
                && p.get("Role").and_then(as_i64) == Some(role))
        });
        if override_flag {
            let ty = obj.get("Type").and_then(as_i64).unwrap_or(0);
            let value = match obj.get("Value") {
                Some(Value::String(s)) => s.clone(),
                Some(Value::Bool(b)) => (if *b { "True" } else { "False" }).to_string(),
                Some(Value::Number(n)) => n.to_string(),
                _ => String::new(),
            };
            stored.push(json!({
                "Override": true,
                "Permission": permission,
                "Role": role,
                "Type": ty,
                "Value": value
            }));
        }
    }
    conn.execute(
        "INSERT INTO subroom_permissions (room_id, subroom_id, data) VALUES (?1, ?2, ?3)
         ON CONFLICT(room_id, subroom_id) DO UPDATE SET data = excluded.data",
        params![room_id, subroom_id, serde_json::to_string(&stored)?],
    )?;
    json_status(
        StatusCode::OK,
        json!({ "Value": serve_room(room), "Success": true, "Error": Value::Null, "error_id": Value::Null }),
    )
}

async fn subroom_data_post(
    State(state): State<AppState>,
    headers: HeaderMap,
    Path((room_id, subroom_id)): Path<(i64, i64)>,
    body: Bytes,
) -> ApiResult {
    let caller = account_id(&state, &headers).await?;
    let fields = parse_body(&headers, &body).unwrap_or_default();
    let conn = state.db.lock().await;
    ensure_rooms_schema(&conn)?;
    let Some(mut room) = load_room(&conn, room_id)? else {
        return json_status(
            StatusCode::OK,
            json!(room_envelope(None, "This room does not exist!")),
        );
    };
    if !can_manage(&room, caller) {
        return json_status(StatusCode::FORBIDDEN, json!({ "error": "Forbidden" }));
    }
    let Some(idx) = subroom_index(&room, subroom_id) else {
        return json_status(
            StatusCode::NOT_FOUND,
            json!({ "error": "Subroom not found" }),
        );
    };
    let now = now_iso();
    let data_blob = form_first(&fields, "dataBlob")
        .or_else(|| form_first(&fields, "DataBlob"))
        .or_else(|| form_first(&fields, "data"))
        .or_else(|| form_first(&fields, "SubRoomData"))
        .unwrap_or_default();
    let next_save: i64 = conn.query_row(
        "SELECT COALESCE(MAX(save_id), 0) + 1 FROM subroom_saves",
        [],
        |row| row.get(0),
    )?;
    let save = json!({
        "SubRoomDataSaveId": next_save, "SubRoomId": subroom_id, "DataBlob": if data_blob.is_empty() { Value::Null } else { json!(data_blob) },
        "ReferencedUnityAssetIds": [], "UnitySubAssets": [], "ReferencedUnityAssets": [],
        "PersistenceVersion": 0, "OMVersion": 0, "UgcSubVersion": 0,
        "SavedByAccountId": caller, "SavedOnPlatform": 0, "SavedOnDeviceClass": 0,
        "Description": form_first(&fields, "description").unwrap_or_default(), "Tags": [], "ModerationState": 0,
        "CreatedAt": now,
    });
    conn.execute(
        "INSERT INTO subroom_saves (room_id, subroom_id, data, created_at) VALUES (?1, ?2, ?3, ?4)",
        params![room_id, subroom_id, save.to_string(), now_secs()],
    )?;
    let mut subs = room
        .get("SubRooms")
        .and_then(Value::as_array)
        .cloned()
        .unwrap_or_default();
    if let Some(sub) = subs.get_mut(idx).and_then(Value::as_object_mut) {
        sub.insert("CreatorAccountId".into(), json!(caller));
        sub.insert("CurrentSave".into(), save.clone());
        sub.insert("DataSavedAt".into(), json!(now));
    }
    if let Some(obj) = room.as_object_mut() {
        obj.insert("SubRooms".into(), Value::Array(subs));
    }
    save_room(&conn, &room)?;
    json_status(
        StatusCode::OK,
        json!({
            "success": true, "error": "",
            "value": {
                "subRoomDataSave": {
                    "subRoomDataSaveId": next_save, "subRoomId": subroom_id,
                    "unityAssetId": Value::Null, "referencedUnityAssetIds": [],
                    "unityAsset": Value::Null, "unityAssetHash": Value::Null,
                    "dataBlob": save.get("DataBlob").cloned().unwrap_or(Value::Null),
                    "dataBlobHash": Value::Null, "persistenceVersion": 0, "omVersion": 0, "ugcSubVersion": 0,
                    "savedByAccountId": caller, "savedOnPlatform": 0, "savedOnDeviceClass": 0,
                    "description": save.get("Description").cloned().unwrap_or_else(|| json!("")),
                    "createdAt": now,
                }
            }
        }),
    )
}

async fn subroom_saves_get(
    State(state): State<AppState>,
    Path((room_id, subroom_id)): Path<(i64, i64)>,
    uri: Uri,
) -> ApiResult {
    let (skip, take) = page_params(&uri);
    let conn = state.db.lock().await;
    ensure_rooms_schema(&conn)?;
    let mut stmt = conn.prepare(
        "SELECT save_id, data FROM subroom_saves WHERE room_id = ?1 AND subroom_id = ?2 ORDER BY save_id DESC",
    )?;
    let rows: Vec<Value> = stmt
        .query_map(params![room_id, subroom_id], |row| {
            Ok((row.get::<_, i64>(0)?, row.get::<_, String>(1)?))
        })?
        .flatten()
        .filter_map(|(_, s)| serde_json::from_str::<Value>(&s).ok())
        .collect();
    let total = rows.len();
    let page: Vec<Value> = rows.into_iter().skip(skip).take(take).collect();
    json_status(
        StatusCode::OK,
        json!({ "Results": page, "TotalResults": total, "TotalCount": total }),
    )
}

async fn subroom_saves_lite_get(
    State(state): State<AppState>,
    Path((room_id, subroom_id)): Path<(i64, i64)>,
    uri: Uri,
) -> ApiResult {
    subroom_saves_get(State(state), Path((room_id, subroom_id)), uri).await
}

async fn subroom_save_get(
    State(state): State<AppState>,
    Path((room_id, subroom_id, save_id)): Path<(i64, i64, i64)>,
) -> ApiResult {
    let conn = state.db.lock().await;
    ensure_rooms_schema(&conn)?;
    let raw: Option<String> = conn
        .query_row(
            "SELECT data FROM subroom_saves WHERE room_id = ?1 AND subroom_id = ?2 AND save_id = ?3",
            params![room_id, subroom_id, save_id],
            |row| row.get(0),
        )
        .optional()?;
    match raw.and_then(|s| serde_json::from_str::<Value>(&s).ok()) {
        Some(save) => json_status(StatusCode::OK, save),
        None => Err(ApiError::not_found("not_found")),
    }
}

async fn subroom_save_moderation() -> ApiResult {
    json_status(
        StatusCode::OK,
        json!({ "Success": true, "Error": Value::Null, "error_id": Value::Null }),
    )
}

async fn subroom_unityasset() -> ApiResult {
    Err(ApiError::not_found("not_found"))
}

async fn subroom_publish_save() -> ApiResult {
    json_status(
        StatusCode::OK,
        json!({ "Success": true, "Error": Value::Null, "error_id": Value::Null }),
    )
}

async fn subroom_clone(
    State(state): State<AppState>,
    headers: HeaderMap,
    Path((room_id, subroom_id)): Path<(i64, i64)>,
) -> ApiResult {
    let caller = account_id(&state, &headers).await?;
    let conn = state.db.lock().await;
    let Some(mut room) = load_room(&conn, room_id)? else {
        return json_status(
            StatusCode::OK,
            json!(room_envelope(None, "This room does not exist!")),
        );
    };
    if !can_manage(&room, caller) {
        return json_status(StatusCode::FORBIDDEN, json!({ "error": "Forbidden" }));
    }
    let Some(idx) = subroom_index(&room, subroom_id) else {
        return json_status(
            StatusCode::NOT_FOUND,
            json!({ "error": "Subroom not found" }),
        );
    };
    let rooms = load_all_rooms(&conn)?;
    let new_id = next_subroom_id(&conn, &rooms);
    let mut subs = room
        .get("SubRooms")
        .and_then(Value::as_array)
        .cloned()
        .unwrap_or_default();
    let mut copy = subs[idx].clone();
    if let Some(obj) = copy.as_object_mut() {
        obj.insert("SubRoomId".into(), json!(new_id));
        obj.insert("RoomId".into(), json!(room_id));
        if let Some(save) = obj.get_mut("CurrentSave").and_then(Value::as_object_mut) {
            save.insert("SubRoomId".into(), json!(new_id));
        }
    }
    subs.push(copy);
    if let Some(obj) = room.as_object_mut() {
        obj.insert("SubRooms".into(), Value::Array(subs));
    }
    save_room(&conn, &room)?;
    json_status(
        StatusCode::OK,
        json!({ "Value": serve_room(room), "Success": true, "Error": Value::Null, "error_id": Value::Null }),
    )
}

async fn subroom_move(
    State(state): State<AppState>,
    headers: HeaderMap,
    Path((room_id, subroom_id)): Path<(i64, i64)>,
    body: Bytes,
) -> ApiResult {
    let caller = account_id(&state, &headers).await?;
    let fields = parse_body(&headers, &body).unwrap_or_default();
    let target_room: Option<i64> = form_first(&fields, "targetRoomId")
        .or_else(|| form_first(&fields, "roomId"))
        .and_then(|v| v.parse().ok());
    let Some(target_room) = target_room else {
        return json_status(
            StatusCode::OK,
            json!(room_envelope(None, "A target room is required!")),
        );
    };
    if target_room == room_id {
        return json_status(
            StatusCode::OK,
            json!(room_envelope(None, "The subroom is already in that room!")),
        );
    }
    let conn = state.db.lock().await;
    let Some(mut room) = load_room(&conn, room_id)? else {
        return json_status(
            StatusCode::OK,
            json!(room_envelope(None, "This room does not exist!")),
        );
    };
    let Some(mut target) = load_room(&conn, target_room)? else {
        return json_status(
            StatusCode::OK,
            json!(room_envelope(None, "The target room does not exist!")),
        );
    };
    if !can_manage(&room, caller) || !can_manage(&target, caller) {
        return json_status(StatusCode::FORBIDDEN, json!({ "error": "Forbidden" }));
    }
    let Some(idx) = subroom_index(&room, subroom_id) else {
        return json_status(
            StatusCode::NOT_FOUND,
            json!({ "error": "Subroom not found" }),
        );
    };
    let mut room_subs = room
        .get("SubRooms")
        .and_then(Value::as_array)
        .cloned()
        .unwrap_or_default();
    if room_subs.len() <= 1 {
        return json_status(
            StatusCode::OK,
            json!(room_envelope(
                None,
                "A room must have at least one subroom!"
            )),
        );
    }
    let mut moved = room_subs.remove(idx);
    if let Some(obj) = moved.as_object_mut() {
        obj.insert("RoomId".into(), json!(target_room));
    }
    let mut target_subs = target
        .get("SubRooms")
        .and_then(Value::as_array)
        .cloned()
        .unwrap_or_default();
    target_subs.push(moved);
    if let Some(obj) = room.as_object_mut() {
        obj.insert("SubRooms".into(), Value::Array(room_subs));
    }
    if let Some(obj) = target.as_object_mut() {
        obj.insert("SubRooms".into(), Value::Array(target_subs));
    }
    save_room(&conn, &room)?;
    save_room(&conn, &target)?;
    json_status(
        StatusCode::OK,
        json!({ "Value": serve_room(target), "Success": true, "Error": Value::Null, "error_id": Value::Null }),
    )
}

// ---------------------------------------------------------------------------
// Handlers: similar, player data, experience, configs, photon token
// ---------------------------------------------------------------------------

async fn room_similar(
    State(state): State<AppState>,
    Path(room_id): Path<i64>,
    uri: Uri,
) -> ApiResult {
    let (skip, take) = page_params(&uri);
    let conn = state.db.lock().await;
    let rooms = load_all_rooms(&conn)?;
    let Some(source) = rooms.iter().find(|r| room_id_of(r) == room_id) else {
        return json_status(StatusCode::OK, json!({ "Results": [], "TotalResults": 0 }));
    };
    let source_tags: HashSet<String> = room_tags(source)
        .into_iter()
        .filter(|(_, ty)| *ty == 0)
        .map(|(t, _)| t)
        .collect();
    let mut matched: Vec<Value> = rooms
        .into_iter()
        .filter(is_listable)
        .filter(|r| room_id_of(r) != room_id)
        .filter(|r| {
            room_tags(r)
                .iter()
                .any(|(t, ty)| *ty == 0 && source_tags.contains(t))
        })
        .collect();
    matched.sort_by_key(room_id_of);
    let total = matched.len();
    let page: Vec<Value> = matched.into_iter().skip(skip).take(take).collect();
    json_status(
        StatusCode::OK,
        json!({ "Results": serve_rooms(page), "TotalResults": total }),
    )
}

async fn playerdata_get(
    State(state): State<AppState>,
    headers: HeaderMap,
    Path(room_id): Path<i64>,
) -> ApiResult {
    let caller = account_id(&state, &headers).await?;
    let conn = state.db.lock().await;
    let data: Option<String> = conn
        .query_row(
            "SELECT data FROM room_player_data WHERE room_id = ?1 AND account_id = ?2",
            params![room_id, caller],
            |row| row.get(0),
        )
        .optional()?;
    json_status(StatusCode::OK, json!({ "Data": data.unwrap_or_default() }))
}

async fn playerdata_put(
    State(state): State<AppState>,
    headers: HeaderMap,
    Path(room_id): Path<i64>,
    body: Bytes,
) -> ApiResult {
    let caller = account_id(&state, &headers).await?;
    let fields = parse_body(&headers, &body).unwrap_or_default();
    let data = form_first(&fields, "data").unwrap_or_default();
    let conn = state.db.lock().await;
    if load_room(&conn, room_id)?.is_none() {
        return Err(ApiError::not_found("room not found"));
    }
    conn.execute(
        "INSERT INTO room_player_data (room_id, account_id, data) VALUES (?1, ?2, ?3)
         ON CONFLICT(room_id, account_id) DO UPDATE SET data = excluded.data",
        params![room_id, caller, data],
    )?;
    json_status(StatusCode::OK, json!({ "Data": data }))
}

async fn experience_get(State(state): State<AppState>, Path(room_id): Path<i64>) -> ApiResult {
    let conn = state.db.lock().await;
    let Some(room) = load_room(&conn, room_id)? else {
        return Err(ApiError::not_found("room not found"));
    };
    let enabled = room
        .get("progressionEnabled")
        .or_else(|| room.get("ProgressionEnabled"))
        .and_then(as_bool)
        .unwrap_or(false);
    let limit = room
        .get("progressionDailyLimit")
        .or_else(|| room.get("ProgressionDailyLimit"))
        .and_then(as_i64)
        .unwrap_or(0);
    json_status(
        StatusCode::OK,
        json!({ "Enabled": enabled, "DailyLimit": limit }),
    )
}

async fn experience_post(
    State(state): State<AppState>,
    headers: HeaderMap,
    Path(room_id): Path<i64>,
    body: Bytes,
) -> ApiResult {
    let caller = account_id(&state, &headers).await?;
    let fields = parse_body(&headers, &body).unwrap_or_default();
    let enabled = form_first(&fields, "enabled")
        .map(|v| v.eq_ignore_ascii_case("true"))
        .unwrap_or(false);
    let daily_limit: i64 = form_first(&fields, "dailyLimit")
        .and_then(|v| v.parse().ok())
        .unwrap_or(0);
    let conn = state.db.lock().await;
    let Some(mut room) = load_room(&conn, room_id)? else {
        return json_status(
            StatusCode::OK,
            json!(result_envelope(false, Some("This room does not exist!"))),
        );
    };
    if !can_manage(&room, caller) {
        return json_status(StatusCode::FORBIDDEN, json!({ "error": "Forbidden" }));
    }
    if let Some(obj) = room.as_object_mut() {
        obj.insert("progressionEnabled".into(), json!(enabled));
        obj.insert("progressionDailyLimit".into(), json!(daily_limit));
    }
    save_room(&conn, &room)?;
    json_status(StatusCode::OK, json!(result_envelope(true, None)))
}

fn xp_key(room_id: i64, account_id: i64) -> String {
    format!("{room_id}:{account_id}")
}

async fn experience_player_get(
    State(state): State<AppState>,
    headers: HeaderMap,
    Path(room_id): Path<i64>,
) -> ApiResult {
    let caller = account_id(&state, &headers).await?;
    let conn = state.db.lock().await;
    let Some(room) = load_room(&conn, room_id)? else {
        return Err(ApiError::not_found("room not found"));
    };
    let enabled = room
        .get("progressionEnabled")
        .or_else(|| room.get("ProgressionEnabled"))
        .and_then(as_bool)
        .unwrap_or(false);
    let xp: i64 = conn
        .query_row(
            "SELECT value FROM kv_store WHERE ns = 'room_xp' AND key = ?1",
            params![xp_key(room_id, caller)],
            |row| row.get::<_, String>(0),
        )
        .optional()?
        .and_then(|v| v.parse().ok())
        .unwrap_or(0);
    json_status(
        StatusCode::OK,
        json!({
            "Experience": xp, "RoomExperienceEnabled": enabled,
            "ConcurrencyCode": uuid::Uuid::new_v4().to_string(),
        }),
    )
}

async fn experience_player_post(
    State(state): State<AppState>,
    headers: HeaderMap,
    Path(room_id): Path<i64>,
    body: Bytes,
) -> ApiResult {
    let caller = account_id(&state, &headers).await?;
    let fields = parse_body(&headers, &body).unwrap_or_default();
    let increment: i64 = form_first(&fields, "increment")
        .and_then(|v| v.parse().ok())
        .unwrap_or(0);
    let conn = state.db.lock().await;
    let Some(room) = load_room(&conn, room_id)? else {
        return Err(ApiError::not_found("room not found"));
    };
    let enabled = room
        .get("progressionEnabled")
        .or_else(|| room.get("ProgressionEnabled"))
        .and_then(as_bool)
        .unwrap_or(false);
    let key = xp_key(room_id, caller);
    let current: i64 = conn
        .query_row(
            "SELECT value FROM kv_store WHERE ns = 'room_xp' AND key = ?1",
            params![key],
            |row| row.get::<_, String>(0),
        )
        .optional()?
        .and_then(|v| v.parse().ok())
        .unwrap_or(0);
    let updated = current + increment.max(0);
    conn.execute(
        "INSERT INTO kv_store (ns, key, value) VALUES ('room_xp', ?1, ?2)
         ON CONFLICT(ns, key) DO UPDATE SET value = excluded.value",
        params![key, updated.to_string()],
    )?;
    json_status(
        StatusCode::OK,
        json!({
            "Experience": updated, "RoomExperienceEnabled": enabled,
            "ConcurrencyCode": uuid::Uuid::new_v4().to_string(),
        }),
    )
}

async fn publish_state_configs() -> ApiResult {
    json_status(
        StatusCode::OK,
        json!({
            "value": {
                "UpdateMaxCount": 3,
                "UpdateRollingWindowInDays": 365,
                "UpdateExpirationInDays": 30,
                "UpdateCooldownInDays": 45,
            },
            "success": true,
            "error_id": null,
            "error": null,
        }),
    )
}

async fn photon_access_token(State(state): State<AppState>, headers: HeaderMap) -> ApiResult {
    let account = require_account(&state, &headers).await?;
    let conn = state.db.lock().await;
    let presence = presence_info(&conn, account.account_id);
    let room_id = presence.map(|(room_id, _, _)| room_id);
    let subroom_id = presence.map(|(_, subroom_id, _)| subroom_id).unwrap_or(0);
    let instance = presence.map(|(_, _, instance_id)| instance_id);
    let role = room_id
        .and_then(|rid| load_room(&conn, rid).ok().flatten())
        .map(|room| role_in(&room, account.account_id))
        .unwrap_or(ROLE_NONE);
    let overrides = match room_id {
        Some(rid) if subroom_id != 0 => load_permission_overrides(&conn, rid, subroom_id),
        _ => Vec::new(),
    };
    json_status(
        StatusCode::OK,
        json!({
            "Permissions": photon_permissions(account.account_id, role, &overrides),
            "PhotonAccessToken": "",
            "RoomInstanceId": instance,
        }),
    )
}

async fn unity_assets_baked_bulk(
    State(state): State<AppState>,
    headers: HeaderMap,
    body: Bytes,
) -> ApiResult {
    let _ = state;
    let fields = parse_body(&headers, &body).unwrap_or_default();
    let target = form_first(&fields, "target").and_then(|v| v.trim().parse::<i64>().ok());
    if target.is_none() {
        return json_status(StatusCode::OK, json!([]));
    }
    let _ = form_all(&fields, "id");
    json_status(StatusCode::OK, json!([]))
}

async fn unity_asset_get() -> ApiResult {
    Err(ApiError::not_found("not_found"))
}

async fn openapi() -> ApiResult {
    json_status(
        StatusCode::OK,
        json!({
            "openapi": "3.1.0",
            "info": { "title": "recflare rooms (Rust)", "version": env!("CARGO_PKG_VERSION") },
            "paths": {}
        }),
    )
}

// ---------------------------------------------------------------------------
// Router
// ---------------------------------------------------------------------------

pub fn router() -> Router<AppState> {
    Router::new()
        .route("/", get(health))
        .route("/rooms", get(room_lookup))
        .route("/rooms/create", post(rooms_create))
        .route("/rooms/search", get(room_search))
        .route("/rooms/search/name", get(room_search_name))
        .route("/rooms/autocomplete_search", get(room_autocomplete))
        .route("/rooms/hot", get(room_hot))
        .route("/rooms/curated_playlists", get(room_curated_playlists))
        .route("/rooms/carousel/rising", get(room_rising))
        .route("/rooms/base", get(room_base))
        .route("/rooms/recommendations", get(room_recommendations))
        .route("/featuredrooms/current", get(featured_rooms))
        .route("/rooms/bulk", get(rooms_bulk_get).post(rooms_bulk_post))
        .route("/roomserver/rooms/createdby/me", get(rooms_created_by_me))
        .route("/rooms/ownedby/me", get(rooms_owned_by_me))
        .route("/rooms/createdby/me", get(rooms_created_by_me))
        .route("/rooms/contributedby/me", get(rooms_contributed_by_me))
        .route("/dormroom/me", get(dormroom_get).put(dormroom_put))
        .route("/rooms/ownedby/{account_id}", get(rooms_owned_by_account))
        .route("/showcase/{player_id}", get(showcase_get))
        .route("/rooms/favoritedby/me", get(favorited_by_me))
        .route("/rooms/visitedby/me", get(visited_by_me))
        .route("/rooms/visitedby/me/count", get(visited_by_me_count))
        .route("/rooms/visitedby/{player_id}", get(visited_by_player))
        .route("/rooms/{room_id}/boosts/count", get(boost_room_count))
        .route(
            "/rooms/{room_id}/boosts/{player_id}/count",
            get(boost_player_count),
        )
        .route("/rooms/{room_id}/boosts/counts", post(boost_counts_post))
        .route("/rooms/{room_id}/interactionby/me", get(interaction_get))
        .route(
            "/rooms/{room_id}/interactionby/me/cheer",
            put(interaction_cheer_put).delete(interaction_cheer_delete),
        )
        .route(
            "/rooms/{room_id}/interactionby/me/favorite",
            put(interaction_favorite_put).delete(interaction_favorite_delete),
        )
        .route("/rooms/{room_id}/clone", post(room_clone))
        .route("/rooms/{room_id}/description", put(room_description_put))
        .route("/rooms/{room_id}/name", put(room_name_put))
        .route("/rooms/{room_id}/tags", put(room_tags_put))
        .route("/rooms/{room_id}/image", put(room_image_put))
        .route(
            "/rooms/{room_id}/accessibility",
            put(room_accessibility_put),
        )
        .route("/rooms/{room_id}/cloning", put(room_cloning_put))
        .route(
            "/rooms/{room_id}/max_player_calculation_mode",
            put(room_max_players_mode_put),
        )
        .route("/rooms/{room_id}/warning", put(room_warning_put))
        .route("/rooms/{room_id}/anticheat", put(room_anticheat_put))
        .route("/rooms/{room_id}/loadscreen", put(room_loadscreen_put))
        .route("/rooms/{room_id}/exclude", put(room_exclude_put))
        .route("/rooms/{room_id}", get(room_get).delete(room_delete))
        .route("/rooms/{room_id}/roles", get(room_roles_get))
        .route("/rooms/{room_id}/roles/{account_id}", put(room_role_put))
        .route(
            "/rooms/{room_id}/roles/{account_id}/invite",
            put(room_role_invite),
        )
        .route(
            "/rooms/{room_id}/bans",
            get(room_bans_get).post(room_ban_post),
        )
        .route("/rooms/{room_id}/bans/history", get(room_bans_history))
        .route("/rooms/{room_id}/bans/bulk", delete(room_bans_bulk_delete))
        .route(
            "/rooms/{room_id}/bans/{player_id}/isBanned",
            get(room_ban_is_banned),
        )
        .route(
            "/Room_server/rooms/{room_id}/bans/{player_id}/isBanned",
            get(room_ban_is_banned_enveloped),
        )
        .route("/rooms/{room_id}/bans/{player_id}", delete(room_ban_delete))
        .route(
            "/rooms/{room_id}/leaderboards/{leaderboard_id}",
            post(room_leaderboard_write).delete(room_leaderboard_write),
        )
        .route("/rooms/{room_id}/similar", get(room_similar))
        .route(
            "/rooms/{room_id}/playerdata/me",
            get(playerdata_get).put(playerdata_put),
        )
        .route(
            "/rooms/{room_id}/experience",
            get(experience_get).post(experience_post),
        )
        .route(
            "/rooms/{room_id}/experience/player",
            get(experience_player_get).post(experience_player_post),
        )
        .route("/rooms/{room_id}/subrooms", post(subroom_create))
        .route(
            "/rooms/{room_id}/subrooms/{subroom_id}",
            delete(subroom_delete),
        )
        .route(
            "/rooms/{room_id}/subrooms/{subroom_id}/modify",
            put(subroom_modify),
        )
        .route(
            "/rooms/{room_id}/subrooms/{subroom_id}/accessibility",
            put(subroom_accessibility_put),
        )
        .route(
            "/rooms/{room_id}/subrooms/{subroom_id}/permissions",
            get(subroom_permissions_get).put(subroom_permissions_put),
        )
        .route(
            "/rooms/{room_id}/subrooms/{subroom_id}/data",
            post(subroom_data_post),
        )
        .route(
            "/rooms/{room_id}/subrooms/{subroom_id}/clone",
            post(subroom_clone),
        )
        .route(
            "/rooms/{room_id}/subrooms/{subroom_id}/move",
            post(subroom_move),
        )
        .route(
            "/rooms/{room_id}/subrooms/{subroom_id}/publish_save",
            post(subroom_publish_save),
        )
        .route(
            "/rooms/{room_id}/subrooms/{subroom_id}/saves",
            get(subroom_saves_get),
        )
        .route(
            "/rooms/{room_id}/subrooms/{subroom_id}/saves/no_unity_assets",
            get(subroom_saves_lite_get),
        )
        .route(
            "/rooms/{room_id}/subrooms/{subroom_id}/saves/{save_id}",
            get(subroom_save_get),
        )
        .route(
            "/rooms/{room_id}/subrooms/{subroom_id}/datasaves/{save_id}/requestAutomatedModeration",
            post(subroom_save_moderation),
        )
        .route(
            "/rooms/{room_id}/subrooms/{subroom_id}/unityasset",
            get(subroom_unityasset),
        )
        .route("/publishState/configs", get(publish_state_configs))
        .route("/photon_access_token", get(photon_access_token))
        .route("/unity_assets/baked/bulk", post(unity_assets_baked_bulk))
        .route(
            "/unity_assets/{unity_asset_id}/{target}/{version}",
            get(unity_asset_get),
        )
        .route("/openapi.json", get(openapi))
}
